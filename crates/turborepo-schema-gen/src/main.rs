//! turbo-schema-gen: Generate JSON Schema and TypeScript types from Rust types
//!
//! This binary generates `schema.json`, `schema.v2.json`, TypeScript type
//! definitions, and the docs configuration key table from the Rust source of
//! truth in `turborepo-turbo-json`.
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
//! turbo-schema-gen docs -o apps/docs/content/docs/reference/configuration.mdx
//! ```

use std::{fs, io::Write, path::PathBuf, str::FromStr};

use schemars::{schema::RootSchema, schema_for};
use turborepo_turbo_json::RawTurboJson;
use usage::{Cli as UsageCli, Subcommands};

pub mod docs;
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

    /// Update the docs page with the generated configuration key table
    Docs {
        /// Docs page to update (defaults to stdout)
        #[usage(short = 'o', long)]
        output: Option<PathBuf>,
    },

    /// Verify generated files match current Rust types
    Verify {
        /// Path to existing schema.json
        #[usage(long)]
        schema: Vec<PathBuf>,

        /// Path to existing TypeScript types
        #[usage(long)]
        typescript: Option<PathBuf>,

        /// Docs page to verify the generated key table against
        #[usage(long)]
        docs: Option<PathBuf>,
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

        Commands::Docs { output } => {
            let table = docs::generate_key_table(&generate_schema());
            if let Some(path) = output {
                let existing = fs::read_to_string(&path)?;
                let region = docs::render_docs_region(&table);
                let updated = docs::replace_docs_region(&existing, &region)
                    .map_err(|message| format!("{}: {message}", path.display()))?;
                fs::write(&path, updated)?;
                turborepo_stdio::stderrln!("Wrote output to {}", path.display());
            } else {
                turborepo_stdio::stdout().write_all(table.as_bytes())?;
            }
        }

        Commands::Verify {
            schema,
            typescript,
            docs,
        } => {
            let mut success = true;

            for schema_path in schema {
                if !verify_schema(&schema_path)? {
                    success = false;
                }
            }

            if let Some(ts_path) = typescript
                && !verify_typescript(&ts_path)?
            {
                success = false;
            }

            if let Some(docs_path) = docs
                && !verify_docs(&docs_path)?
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
    typescript::generate_typescript(&generate_schema())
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

/// Verify that the docs page includes the generated configuration key table
fn verify_docs(path: &PathBuf) -> Result<bool, Box<dyn std::error::Error>> {
    let existing = fs::read_to_string(path)?;
    let table = docs::generate_key_table(&generate_schema());
    let expected = docs::render_docs_region(&table);

    let matches = docs::docs_region(&existing).is_ok_and(|region| region == expected);
    if matches {
        turborepo_stdio::stderrln!("Docs key table verification passed: {}", path.display());
        Ok(true)
    } else {
        turborepo_stdio::stderrln!("Docs key table verification FAILED: {}", path.display());
        turborepo_stdio::stderrln!("Generated key table differs from the docs page.");
        turborepo_stdio::stderrln!(
            "Run `turbo-schema-gen docs -o {}` to update.",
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
        let typescript = super::generate_typescript();
        let interfaces = parse_typescript_interfaces(&typescript);
        assert!(typescript.contains("experimentalSetup?: boolean;"));
        assert!(!typescript_keys("WorkspaceSchema", &interfaces).contains("futureFlags"));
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
        let typescript = super::generate_typescript();
        let interfaces = parse_typescript_interfaces(&typescript);
        let setup = &schema["properties"]["setup"]["anyOf"][0]["$ref"];
        assert_eq!(setup, "#/definitions/SetupPolicy");
        let tools = &schema["definitions"]["ToolPolicy"]["enum"];
        assert_eq!(tools, &serde_json::json!(["managed", "skip"]));
        assert!(typescript.contains("export interface ToolchainSetupPolicy {"));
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
        assert!(typescript.contains("additionalTools?: Record<string, AdditionalTool>;"));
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
        assert!(typescript.contains("registries?: Array<SetupRegistry>;"));
        assert!(typescript.contains("setup?: SetupPolicy;"));
        assert!(typescript_keys("RootSchema", &interfaces).contains("setup"));
        assert!(!typescript_keys("WorkspaceSchema", &interfaces).contains("setup"));
    }

    #[test]
    fn task_tags_are_optional_string_arrays() {
        let schema = serde_json::to_value(super::generate_schema()).unwrap();
        let typescript = super::generate_typescript();
        let pipeline = &schema["definitions"]["Pipeline"];
        let tags = &pipeline["properties"]["tags"];
        assert_eq!(tags["type"], serde_json::json!(["array", "null"]));
        assert_eq!(tags["items"]["$ref"], "#/definitions/String");
        assert!(
            pipeline["required"]
                .as_array()
                .is_none_or(|fields| { !fields.contains(&serde_json::json!("tags")) })
        );
        assert!(typescript.contains("tags?: Array<string>;"));
        assert!(typescript.contains("`$TURBO_EXTENDS$`"));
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
        let typescript = super::generate_typescript();
        let interfaces = parse_typescript_interfaces(&typescript);
        for interface in ["RootSchema", "WorkspaceSchema"] {
            assert!(typescript_keys(interface, &interfaces).contains("tags"));
        }
        assert!(typescript.contains("tags?: Array<string>;"));
        assert!(typescript.contains("Arbitrary string labels"));
        assert!(typescript.contains("root package"));
    }

    #[test]
    fn checked_in_schema_v2_matches_schema() {
        let schema = include_str!("../../../packages/turbo-types/schemas/schema.json");
        let schema_v2 = include_str!("../../../packages/turbo-types/schemas/schema.v2.json");
        assert_eq!(
            schema, schema_v2,
            "schema.v2.json must stay identical to schema.json"
        );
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
            command: Commands::Docs { output },
        } = Cli::parse_from(&[
            OsStr::new("docs"),
            OsStr::new("--output"),
            OsStr::new("configuration.mdx"),
        ])
        .unwrap()
        else {
            panic!("expected docs command");
        };
        assert_eq!(output, Some(PathBuf::from("configuration.mdx")));

        let Cli {
            command:
                Commands::Verify {
                    schema,
                    typescript,
                    docs,
                },
        } = Cli::parse_from(&[
            OsStr::new("verify"),
            OsStr::new("--schema"),
            OsStr::new("schema.json"),
            OsStr::new("--schema"),
            OsStr::new("schema.v2.json"),
            OsStr::new("--typescript"),
            OsStr::new("types.ts"),
            OsStr::new("--docs"),
            OsStr::new("configuration.mdx"),
        ])
        .unwrap()
        else {
            panic!("expected verify command");
        };
        assert_eq!(
            schema,
            vec![
                PathBuf::from("schema.json"),
                PathBuf::from("schema.v2.json")
            ]
        );
        assert_eq!(typescript, Some(PathBuf::from("types.ts")));
        assert_eq!(docs, Some(PathBuf::from("configuration.mdx")));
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
