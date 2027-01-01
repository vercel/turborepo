#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::{BTreeMap, BTreeSet};

use serde::Deserialize;
use turbopath::{AbsoluteSystemPath, AbsoluteSystemPathBuf};
use turborepo_repository::{
    bootstrap::javascript::{JavaScriptWorkspace, PackageManagerFallback},
    package_json::PackageJson,
    package_manager::{Error as PackageManagerError, JsPackageManager},
    repo_files::RepoFiles,
};

const TABLE: &str = include_str!("fixtures/repository-conformance/cases.json");

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Table {
    policies: BTreeMap<String, String>,
    cases: Vec<Case>,
}

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum Case {
    Agreement {
        name: String,
        files: BTreeMap<String, FileContents>,
        expected: Answer,
        rust: RustContract,
    },
    Divergence {
        name: String,
        files: BTreeMap<String, FileContents>,
        divergence: Divergence,
        rust: RustContract,
    },
}

#[derive(Deserialize)]
#[serde(untagged)]
enum FileContents {
    Text(String),
    Json(serde_json::Value),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Divergence {
    rust: Answer,
    typescript: Answer,
    policy: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RustContract {
    manager: Option<ExpectedManager>,
    display: Option<String>,
    error: Option<ExpectedError>,
    declaration_error: Option<ExpectedError>,
    detect: Option<DetectExpectation>,
    lockfile: Option<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum Answer {
    Npm,
    Pnpm,
    Yarn,
    Bun,
    Vlt,
    Nub,
    Aube,
    Unresolved,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
enum ExpectedManager {
    #[serde(rename = "npm")]
    Npm,
    #[serde(rename = "pnpm6")]
    Pnpm6,
    #[serde(rename = "pnpm")]
    Pnpm,
    #[serde(rename = "pnpm9")]
    Pnpm9,
    #[serde(rename = "yarn")]
    Yarn,
    #[serde(rename = "berry")]
    Berry,
    #[serde(rename = "bun")]
    Bun,
    #[serde(rename = "vlt")]
    Vlt,
    #[serde(rename = "nub:npm")]
    NubNpm,
    #[serde(rename = "nub:pnpm")]
    NubPnpm,
    #[serde(rename = "nub:pnpm9")]
    NubPnpm9,
    #[serde(rename = "nub:bun")]
    NubBun,
    #[serde(rename = "aube:npm")]
    AubeNpm,
    #[serde(rename = "aube:pnpm9")]
    AubePnpm9,
}

impl ExpectedManager {
    fn into_package_manager(self) -> JsPackageManager {
        match self {
            Self::Npm => JsPackageManager::npm(),
            Self::Pnpm6 => JsPackageManager::pnpm6(),
            Self::Pnpm => JsPackageManager::pnpm(),
            Self::Pnpm9 => JsPackageManager::pnpm9(),
            Self::Yarn => JsPackageManager::yarn(),
            Self::Berry => JsPackageManager::berry(),
            Self::Bun => JsPackageManager::bun(),
            Self::Vlt => JsPackageManager::vlt(),
            Self::NubNpm => JsPackageManager::nub(JsPackageManager::npm().lockfile_format()),
            Self::NubPnpm => JsPackageManager::nub(JsPackageManager::pnpm().lockfile_format()),
            Self::NubPnpm9 => JsPackageManager::nub(JsPackageManager::pnpm9().lockfile_format()),
            Self::NubBun => JsPackageManager::nub(JsPackageManager::bun().lockfile_format()),
            Self::AubeNpm => JsPackageManager::aube(JsPackageManager::npm().lockfile_format()),
            Self::AubePnpm9 => JsPackageManager::aube(JsPackageManager::pnpm9().lockfile_format()),
        }
    }

    fn config_name(self) -> &'static str {
        match self {
            Self::Npm => "npm",
            Self::Pnpm6 => "pnpm6",
            Self::Pnpm => "pnpm",
            Self::Pnpm9 => "pnpm9",
            Self::Yarn => "yarn",
            Self::Berry => "berry",
            Self::Bun => "bun",
            Self::Vlt => "vlt",
            Self::NubNpm | Self::NubPnpm | Self::NubPnpm9 | Self::NubBun => "nub",
            Self::AubeNpm | Self::AubePnpm9 => "aube",
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ExpectedError {
    MissingPackageManager,
    NoPackageManager,
    InvalidPackageManager,
    BunBinaryLockfile,
    UnrecognizedYarnLockfile,
    InvalidDevEngines(String),
    LockfileMismatch { declared: String, detected: String },
    MultiplePackageManagers(Vec<String>),
}

impl ExpectedError {
    fn matches(&self, error: &PackageManagerError) -> Result<(), String> {
        match (self, error) {
            (Self::MissingPackageManager, PackageManagerError::MissingPackageManager) => {
                if error.to_string().contains("devEngines.packageManager") {
                    Ok(())
                } else {
                    Err(format!(
                        "MissingPackageManager message omitted `devEngines.packageManager`: \
                         {error}"
                    ))
                }
            }
            (Self::NoPackageManager, PackageManagerError::NoPackageManager(_)) => Ok(()),
            (Self::InvalidPackageManager, PackageManagerError::InvalidPackageManager { .. }) => {
                Ok(())
            }
            (Self::BunBinaryLockfile, PackageManagerError::BunBinaryLockfile) => Ok(()),
            (Self::UnrecognizedYarnLockfile, PackageManagerError::UnrecognizedYarnLockfile(_)) => {
                Ok(())
            }
            (
                Self::InvalidDevEngines(expected_substring),
                PackageManagerError::InvalidDevEnginesPackageManager { message, .. },
            ) => {
                if message.contains(expected_substring) {
                    Ok(())
                } else {
                    Err(format!(
                        "expected InvalidDevEnginesPackageManager containing \
                         {expected_substring:?}, got {message:?}"
                    ))
                }
            }
            (
                Self::LockfileMismatch { declared, detected },
                PackageManagerError::PackageManagerLockfileMismatch {
                    declared: actual_declared,
                    detected: actual_detected,
                    ..
                },
            ) => {
                if actual_declared == declared && actual_detected == detected {
                    Ok(())
                } else {
                    Err(format!(
                        "expected lockfile mismatch ({declared}, {detected}), got \
                         ({actual_declared}, {actual_detected})"
                    ))
                }
            }
            (
                Self::MultiplePackageManagers(expected),
                PackageManagerError::MultiplePackageManagers { managers },
            ) => {
                if managers == expected {
                    Ok(())
                } else {
                    Err(format!(
                        "expected MultiplePackageManagers {expected:?}, got {managers:?}"
                    ))
                }
            }
            (expected, actual) => Err(format!("expected {expected:?}, got {actual:?}")),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum DetectExpectation {
    Manager(ExpectedManager),
    Error { error: ExpectedError },
}

impl Answer {
    fn of(package_manager: &JsPackageManager) -> Self {
        match package_manager.command() {
            "npm" => Answer::Npm,
            "pnpm" => Answer::Pnpm,
            "yarn" => Answer::Yarn,
            "bun" => Answer::Bun,
            "vlt" => Answer::Vlt,
            "nub" => Answer::Nub,
            "aube" => Answer::Aube,
            other => unreachable!("unknown package manager command {other}"),
        }
    }
}

impl Case {
    fn name(&self) -> &str {
        match self {
            Case::Agreement { name, .. } | Case::Divergence { name, .. } => name,
        }
    }

    fn files(&self) -> &BTreeMap<String, FileContents> {
        match self {
            Case::Agreement { files, .. } | Case::Divergence { files, .. } => files,
        }
    }

    fn rust_answer(&self) -> Answer {
        match self {
            Case::Agreement { expected, .. } => *expected,
            Case::Divergence { divergence, .. } => divergence.rust,
        }
    }

    fn rust(&self) -> &RustContract {
        match self {
            Case::Agreement { rust, .. } | Case::Divergence { rust, .. } => rust,
        }
    }
}

fn materialize(
    files: &BTreeMap<String, FileContents>,
) -> (tempfile::TempDir, AbsoluteSystemPathBuf) {
    let directory = tempfile::tempdir().unwrap();
    let root = AbsoluteSystemPathBuf::try_from(directory.path()).unwrap();
    for (path, contents) in files {
        let components = path.split('/').collect::<Vec<_>>();
        let path = root.join_components(&components);
        if let Some(parent) = path.parent() {
            parent.create_dir_all().unwrap();
        }
        match contents {
            FileContents::Text(text) => path.create_with_contents(text).unwrap(),
            FileContents::Json(value) => path
                .create_with_contents(format!(
                    "{}\n",
                    serde_json::to_string_pretty(value).unwrap()
                ))
                .unwrap(),
        }
    }
    (directory, root)
}

#[test]
fn repository_conformance() {
    let table: Table = serde_json::from_str(TABLE).unwrap();
    check_table(&table);
    check_rows(&table);
}

fn check_table(table: &Table) {
    let mut names = BTreeSet::new();
    let mut referenced = BTreeSet::new();
    for case in &table.cases {
        assert!(
            names.insert(case.name()),
            "duplicate conformance case name {:?}",
            case.name()
        );
        if let Case::Divergence {
            name, divergence, ..
        } = case
        {
            assert_ne!(
                divergence.rust, divergence.typescript,
                "{name} is listed as a divergence but both sides answer the same"
            );
            referenced.insert(divergence.policy.as_str());
        }

        let answer = case.rust_answer();
        let contract = case.rust();
        if answer == Answer::Unresolved {
            assert!(
                contract.error.is_some(),
                "{}: unresolved case must state rust.error",
                case.name()
            );
            assert!(
                contract.manager.is_none() && contract.display.is_none(),
                "{}: unresolved case must not state rust.manager or rust.display",
                case.name()
            );
        } else {
            let expected_manager = contract
                .manager
                .unwrap_or_else(|| panic!("{}: resolved case must state rust.manager", case.name()))
                .into_package_manager();
            assert_eq!(
                Answer::of(&expected_manager),
                answer,
                "{}: rust.manager disagrees with expected family",
                case.name()
            );
            assert!(
                contract.display.is_some(),
                "{}: resolved case must state rust.display",
                case.name()
            );
            assert!(
                contract.error.is_none(),
                "{}: resolved case must not state rust.error",
                case.name()
            );
        }
    }
    for policy in &referenced {
        assert!(
            table.policies.contains_key(*policy),
            "divergence names policy {policy}, which the table does not define"
        );
    }
    for policy in table.policies.keys() {
        assert!(
            referenced.contains(policy.as_str()),
            "policy {policy} explains no divergence"
        );
    }
}

fn check_case(case: &Case, root: &AbsoluteSystemPath, failures: &mut Vec<String>) {
    let name = case.name();
    let contract = case.rust();
    let package_json = match PackageJson::load(&root.join_component("package.json")) {
        Ok(package_json) => package_json,
        Err(err) => {
            failures.push(format!("{name}: failed to load package.json: {err}"));
            return;
        }
    };

    let info_result = JsPackageManager::read_or_detect_package_manager_info(&package_json, root);
    let manager_result = JsPackageManager::read_or_detect_package_manager(&package_json, root);
    let workspace_result = JavaScriptWorkspace::resolve(
        root,
        &package_json,
        &RepoFiles::new(),
        PackageManagerFallback::InvalidDeclaration,
    );
    let declaration_result = JsPackageManager::get_package_manager(root, &package_json);

    match case.rust_answer() {
        Answer::Unresolved => {
            let expected_error = contract.error.as_ref().unwrap();
            for (label, actual) in [
                (
                    "read_or_detect_package_manager_info",
                    info_result.err().ok_or_else(|| "unexpected Ok".to_string()),
                ),
                (
                    "read_or_detect_package_manager",
                    manager_result
                        .err()
                        .ok_or_else(|| "unexpected Ok".to_string()),
                ),
                (
                    "JavaScriptWorkspace::resolve",
                    workspace_result
                        .err()
                        .ok_or_else(|| "unexpected Ok".to_string()),
                ),
            ] {
                match actual {
                    Ok(err) => {
                        if let Err(msg) = expected_error.matches(&err) {
                            failures.push(format!("{name} ({label}): {msg}"));
                        }
                    }
                    Err(msg) => failures.push(format!("{name} ({label}): {msg}")),
                }
            }

            let expected_decl = contract
                .declaration_error
                .as_ref()
                .unwrap_or(expected_error);
            match declaration_result {
                Ok(manager) => failures.push(format!(
                    "{name} (get_package_manager): expected {expected_decl:?}, got Ok({manager:?})"
                )),
                Err(err) => {
                    if let Err(msg) = expected_decl.matches(&err) {
                        failures.push(format!("{name} (get_package_manager): {msg}"));
                    }
                }
            }
        }
        expected_family => {
            let expected_kind = contract.manager.unwrap();
            let expected_manager = expected_kind.into_package_manager();
            let expected_display = contract.display.as_deref().unwrap();

            match info_result {
                Ok(info) => {
                    if info.to_string() != expected_display {
                        failures.push(format!(
                            "{name} (info display): expected {expected_display:?}, got {:?}",
                            info.to_string()
                        ));
                    }
                }
                Err(err) => failures.push(format!(
                    "{name} (read_or_detect_package_manager_info): expected Ok, got Err({err:?})"
                )),
            }

            match manager_result {
                Ok(manager) => {
                    if Answer::of(&manager) != expected_family
                        || manager != expected_manager
                        || manager.name() != expected_kind.config_name()
                    {
                        failures.push(format!(
                            "{name} (read_or_detect_package_manager): expected \
                             {expected_manager:?} ({}), got {manager:?} ({})",
                            expected_kind.config_name(),
                            manager.name()
                        ));
                    }
                    if let Some(expected_lockfile) = &contract.lockfile {
                        let actual_lockfile = manager.lockfile_path(root);
                        let expected_path = root.join_component(expected_lockfile);
                        if actual_lockfile != expected_path {
                            failures.push(format!(
                                "{name} (lockfile_path): expected {expected_path}, got \
                                 {actual_lockfile}"
                            ));
                        }
                    }
                }
                Err(err) => failures.push(format!(
                    "{name} (read_or_detect_package_manager): expected {expected_manager:?}, got \
                     Err({err:?})"
                )),
            }

            match workspace_result {
                Ok(resolved) => {
                    if resolved.package_manager() != &expected_manager {
                        failures.push(format!(
                            "{name} (JavaScriptWorkspace::resolve manager): expected \
                             {expected_manager:?}, got {:?}",
                            resolved.package_manager()
                        ));
                    }
                    let actual_display = resolved.package_manager_display();
                    if actual_display != expected_display {
                        failures.push(format!(
                            "{name} (JavaScriptWorkspace::resolve display): expected \
                             {expected_display:?}, got {actual_display:?}"
                        ));
                    }
                }
                Err(err) => failures.push(format!(
                    "{name} (JavaScriptWorkspace::resolve): expected Ok, got Err({err:?})"
                )),
            }

            match (&contract.declaration_error, declaration_result) {
                (Some(expected_decl), Ok(manager)) => failures.push(format!(
                    "{name} (get_package_manager): expected {expected_decl:?}, got Ok({manager:?})"
                )),
                (Some(expected_decl), Err(err)) => {
                    if let Err(msg) = expected_decl.matches(&err) {
                        failures.push(format!("{name} (get_package_manager): {msg}"));
                    }
                }
                (None, Ok(manager)) => {
                    if manager != expected_manager {
                        failures.push(format!(
                            "{name} (get_package_manager): expected {expected_manager:?}, got \
                             {manager:?}"
                        ));
                    }
                }
                (None, Err(err)) => failures.push(format!(
                    "{name} (get_package_manager): expected {expected_manager:?}, got Err({err:?})"
                )),
            }
        }
    }

    if let Some(expected_detect) = &contract.detect {
        let actual = JsPackageManager::detect_package_manager(root);
        match (expected_detect, actual) {
            (DetectExpectation::Manager(expected), Ok(actual)) => {
                let expected = expected.into_package_manager();
                if actual != expected {
                    failures.push(format!(
                        "{name} (detect_package_manager): expected {expected:?}, got {actual:?}"
                    ));
                }
            }
            (DetectExpectation::Manager(expected), Err(err)) => failures.push(format!(
                "{name} (detect_package_manager): expected {:?}, got Err({err:?})",
                expected.into_package_manager()
            )),
            (DetectExpectation::Error { error }, Ok(actual)) => failures.push(format!(
                "{name} (detect_package_manager): expected {error:?}, got Ok({actual:?})"
            )),
            (DetectExpectation::Error { error }, Err(actual)) => {
                if let Err(msg) = error.matches(&actual) {
                    failures.push(format!("{name} (detect_package_manager): {msg}"));
                }
            }
        }
    }
}

fn check_rows(table: &Table) {
    let mut failures = Vec::new();
    for case in &table.cases {
        let (_directory, root) = materialize(case.files());
        check_case(case, &root, &mut failures);
    }

    assert!(
        failures.is_empty(),
        "{} assertion(s) across {} rows disagreed:\n{}",
        failures.len(),
        table.cases.len(),
        failures.join("\n")
    );
}
