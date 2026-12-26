//! The focused workspace discovery and conversion table. The TypeScript facade
//! test in `packages/turbo-workspaces/__tests__/
//! workspace-conversion-conformance.test.ts` runs the same rows through
//! `@turbo/workspaces`.

// Test code: helpers outside #[test] functions unwrap as tests do.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::{collections::BTreeMap, fs, path::Path};

use serde::Deserialize;
use turborepo_package_manager::Family;
use turborepo_repository::workspace_conversion::{
    self, ConversionError, ConversionErrorKind, ConversionOptions, ConvertTarget, LockfileStep,
    Project,
};

const TABLE: &str = include_str!("fixtures/workspace-conversion/cases.json");

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Table {
    discovery: Vec<DiscoveryCase>,
    conversions: Vec<ConversionCase>,
    errors: Vec<ErrorCase>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct DiscoveryCase {
    name: String,
    files: BTreeMap<String, serde_json::Value>,
    expected: DiscoveryExpected,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct DiscoveryExpected {
    package_manager: String,
    lockfile: String,
    workspace_config: Option<String>,
    globs: Vec<String>,
    workspaces: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct ConversionCase {
    name: String,
    files: BTreeMap<String, serde_json::Value>,
    to: Target,
    options: TableOptions,
    expected_package_manager: String,
    expected_files: BTreeMap<String, serde_json::Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Target {
    name: String,
    version: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct TableOptions {
    dry: bool,
    skip_install: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct ErrorCase {
    name: String,
    operation: String,
    files: BTreeMap<String, serde_json::Value>,
    #[serde(default)]
    to: Option<Target>,
    #[serde(default)]
    options: Option<TableOptions>,
    expected_error: ExpectedError,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct ExpectedError {
    #[serde(rename = "type")]
    kind: String,
    message_contains: String,
}

fn materialize(files: &BTreeMap<String, serde_json::Value>) -> (tempfile::TempDir, String) {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().to_str().unwrap().to_string();
    for (relative, contents) in files {
        let path = Path::new(&root).join(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        match contents {
            serde_json::Value::String(text) => fs::write(path, text).unwrap(),
            value => {
                fs::write(path, serde_json::to_string_pretty(value).unwrap()).unwrap();
            }
        }
    }
    (directory, root)
}

fn relative_name(root: &str, path: &str) -> String {
    Path::new(path)
        .strip_prefix(root)
        .unwrap()
        .to_string_lossy()
        .replace('\\', "/")
}

fn family(name: &str) -> Family {
    Family::parse(name).unwrap()
}

fn conversion_options(options: &TableOptions) -> ConversionOptions {
    ConversionOptions {
        dry: options.dry,
        skip_install: options.skip_install,
        ignore_unchanged_package_manager: false,
    }
}

fn apply_steps(steps: &[LockfileStep]) {
    for step in steps {
        if let LockfileStep::RemoveFile { path } = step {
            match fs::remove_file(path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => panic!("failed to remove {path}: {error}"),
            }
        }
    }
}

fn run_conversion(
    root: &str,
    to: &Target,
    options: ConversionOptions,
) -> Result<Project, ConversionError> {
    let project = Project::discover(root)?;
    let target = ConvertTarget {
        family: family(&to.name),
        version: Some(to.version.clone()),
    };
    workspace_conversion::convert_start(&project, &target, options)?;
    if !options.skip_install {
        let lockfile = workspace_conversion::convert_lock(&project, target.family, options)?;
        apply_steps(&lockfile.steps);
    }
    workspace_conversion::convert_finish(&project, &target, options)?;
    Project::discover(root)
}

#[test]
fn workspace_conversion_conformance() {
    let table: Table = serde_json::from_str(TABLE).unwrap();

    for case in &table.discovery {
        let (_directory, root) = materialize(&case.files);
        let project =
            Project::discover(&root).unwrap_or_else(|error| panic!("{}: {error}", case.name));
        assert_eq!(
            project.package_manager.name(),
            case.expected.package_manager,
            "{}: package manager",
            case.name
        );
        assert_eq!(
            relative_name(&root, &project.paths.lockfile),
            case.expected.lockfile,
            "{}: lockfile",
            case.name
        );
        assert_eq!(
            project
                .paths
                .workspace_config
                .as_deref()
                .map(|path| relative_name(&root, path)),
            case.expected.workspace_config,
            "{}: workspace config",
            case.name
        );
        assert_eq!(
            project.workspace_data.globs, case.expected.globs,
            "{}: globs",
            case.name
        );
        assert_eq!(
            project
                .workspace_data
                .workspaces
                .iter()
                .map(|workspace| workspace.name.as_str())
                .collect::<Vec<_>>(),
            case.expected
                .workspaces
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            "{}: workspaces",
            case.name
        );
    }

    for case in &table.conversions {
        let (_directory, root) = materialize(&case.files);
        let project = run_conversion(&root, &case.to, conversion_options(&case.options))
            .unwrap_or_else(|error| panic!("{}: {error}", case.name));
        assert_eq!(
            project.package_manager.name(),
            case.expected_package_manager,
            "{}: package manager",
            case.name
        );
        for (relative, expected) in &case.expected_files {
            let path = Path::new(&root).join(relative);
            match expected {
                serde_json::Value::Null => {
                    assert!(!path.exists(), "{}: {relative} should be absent", case.name);
                }
                serde_json::Value::String(text) => {
                    let actual = fs::read_to_string(&path)
                        .unwrap_or_else(|_| panic!("{}: {relative} should exist", case.name));
                    assert_eq!(&actual, text, "{}: {relative}", case.name);
                }
                value => {
                    let actual = fs::read_to_string(&path)
                        .unwrap_or_else(|_| panic!("{}: {relative} should exist", case.name));
                    let parsed: serde_json::Value = serde_json::from_str(&actual)
                        .unwrap_or_else(|error| panic!("{}: {relative}: {error}", case.name));
                    assert_eq!(&parsed, value, "{}: {relative}", case.name);
                }
            }
        }
    }

    for case in &table.errors {
        let (_directory, root) = materialize(&case.files);
        let error = match case.operation.as_str() {
            "discover" => Project::discover(&root).unwrap_err(),
            "convert" => {
                let to = case.to.as_ref().expect("convert error row names a target");
                let options = case
                    .options
                    .as_ref()
                    .map(conversion_options)
                    .unwrap_or_default();
                run_conversion(&root, to, options).unwrap_err()
            }
            other => panic!("{}: unknown operation {other}", case.name),
        };
        assert_eq!(
            error.kind.as_str(),
            case.expected_error.kind,
            "{}: error type",
            case.name
        );
        assert!(
            error
                .message
                .contains(&case.expected_error.message_contains),
            "{}: expected {:?} in {:?}",
            case.name,
            case.expected_error.message_contains,
            error.message
        );
    }
}

#[test]
fn conversion_error_kinds_match_the_javascript_names() {
    for (kind, expected) in [
        (
            ConversionErrorKind::PackageManagerAlreadyInUse,
            "package_manager-already_in_use",
        ),
        (
            ConversionErrorKind::BunWorkspaceGlobError,
            "bun-workspace_glob_error",
        ),
        (
            ConversionErrorKind::PackageJsonMissing,
            "package_json-missing",
        ),
        (ConversionErrorKind::InvalidDirectory, "invalid_directory"),
    ] {
        assert_eq!(kind.as_str(), expected);
    }
}
