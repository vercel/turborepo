use std::collections::{BTreeMap, HashSet};

use turborepo_toml::TomlEditor;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("Unable to parse uv.lock: {0}")]
    ParseDocument(#[from] Box<toml::de::Error>),
    #[error("uv.lock is malformed: the [[package]] entries are not a valid array of tables.")]
    MalformedPackageArray,
    #[error("uv.lock package entry is missing a string name")]
    MissingPackageName,
}

/// The lockfile-visible identity of a package selected by uv metadata.
///
/// Multiple uv resolution nodes can share this identity when they are forked
/// only by source or markers. Pruning intentionally retains every matching
/// lockfile entry, which is conservative and leaves uv to interpret the forks.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct UvPackageKey {
    pub name: String,
    pub version: Option<String>,
}

/// The result of mechanically filtering a uv.lock.
#[derive(Debug)]
pub struct PrunedUvLock {
    /// Every retained workspace member, sorted.
    pub members: Vec<String>,
    /// The filtered lockfile, preserving retained package metadata verbatim.
    pub lockfile: String,
}

/// Return package names whose complete lockfile tables changed.
///
/// Dependency ownership remains metadata-derived; this only identifies which
/// pinned package records changed between two lockfiles.
pub fn changed_package_names(previous: &str, current: &str) -> Result<HashSet<String>, Error> {
    fn packages(contents: &str) -> Result<BTreeMap<String, Vec<String>>, Error> {
        let editor = TomlEditor::new(contents).map_err(Box::new)?;
        let packages = editor
            .array_of_tables("package")
            .ok_or(Error::MalformedPackageArray)?;
        let mut by_name = BTreeMap::<String, Vec<String>>::new();
        for package in packages {
            let name = package
                .table
                .get("name")
                .and_then(toml::Value::as_str)
                .ok_or(Error::MissingPackageName)?;
            by_name
                .entry(name.to_string())
                .or_default()
                .push(package.raw);
        }
        for entries in by_name.values_mut() {
            entries.sort();
        }
        Ok(by_name)
    }

    let previous = packages(previous)?;
    let current = packages(current)?;
    Ok(previous
        .keys()
        .chain(current.keys())
        .filter(|name| previous.get(*name) != current.get(*name))
        .cloned()
        .collect())
}

/// Return every package identity present in a syntactically valid uv.lock.
/// Used by conservative prune fallback when uv metadata is unavailable.
pub fn uv_package_keys(contents: &str) -> Result<HashSet<UvPackageKey>, Error> {
    let editor = TomlEditor::new(contents).map_err(Box::new)?;
    let packages = editor
        .array_of_tables("package")
        .ok_or(Error::MalformedPackageArray)?;
    packages
        .iter()
        .map(|package| {
            let name = package
                .table
                .get("name")
                .and_then(toml::Value::as_str)
                .ok_or(Error::MissingPackageName)?;
            Ok(UvPackageKey {
                name: name.to_string(),
                version: package
                    .table
                    .get("version")
                    .and_then(toml::Value::as_str)
                    .map(str::to_string),
            })
        })
        .collect()
}

/// Filter a uv.lock to package identities and workspace members selected by
/// `uv workspace metadata`.
pub fn uv_prune_lock(
    contents: &str,
    kept_packages: &HashSet<UvPackageKey>,
    members: &HashSet<String>,
) -> Result<PrunedUvLock, Error> {
    let mut editor = TomlEditor::new(contents).map_err(Box::new)?;
    let mut malformed = false;
    editor
        .retain_array_of_tables("package", |package| {
            let Some(name) = package.get("name").and_then(toml::Value::as_str) else {
                malformed = true;
                return false;
            };
            let version = package
                .get("version")
                .and_then(toml::Value::as_str)
                .map(str::to_string);
            kept_packages.contains(&UvPackageKey {
                name: name.to_string(),
                version,
            })
        })
        .ok_or(Error::MalformedPackageArray)?;
    if malformed {
        return Err(Error::MissingPackageName);
    }

    editor.retain_array(&["manifest"], "members", |entry| {
        entry.as_str().is_some_and(|name| members.contains(name))
    });

    let mut members = members.iter().cloned().collect::<Vec<_>>();
    members.sort();
    Ok(PrunedUvLock {
        members,
        lockfile: editor.into_string(),
    })
}

#[cfg(test)]
mod test {
    use super::*;

    const LOCK: &str = r#"version = 1
revision = 3

[manifest]
members = ["app", "lib"]

[[package]]
name = "app"
version = "0.1.0"
source = { editable = "packages/app" }
dependencies = [{ name = "dep" }]

[package.metadata]
requires-dist = [{ name = "dep", specifier = ">=1" }]

[[package]]
name = "lib"
version = "0.1.0"
source = { virtual = "packages/lib" }

[[package]]
name = "dep"
version = "1.0.0"
source = { registry = "https://pypi.org/simple" }
wheels = [{ hash = "sha256:abc" }]

[[package]]
name = "unused"
version = "2.0.0"
source = { registry = "https://pypi.org/simple" }
"#;

    #[test]
    fn detects_changed_package_tables_by_name() {
        let current = LOCK.replace("sha256:abc", "sha256:def");
        assert_eq!(
            changed_package_names(LOCK, &current).unwrap(),
            HashSet::from(["dep".to_string()])
        );
    }

    #[test]
    fn ignores_non_package_lockfile_changes() {
        let current = LOCK.replace("revision = 3", "revision = 4");
        assert!(changed_package_names(LOCK, &current).unwrap().is_empty());
    }

    #[test]
    fn filters_packages_and_manifest_members() {
        let kept = HashSet::from([
            UvPackageKey {
                name: "app".to_string(),
                version: Some("0.1.0".to_string()),
            },
            UvPackageKey {
                name: "dep".to_string(),
                version: Some("1.0.0".to_string()),
            },
        ]);
        let members = HashSet::from(["app".to_string()]);
        let pruned = uv_prune_lock(LOCK, &kept, &members).unwrap();
        assert_eq!(pruned.members, vec!["app"]);
        assert!(pruned.lockfile.contains("name = \"app\""));
        assert!(pruned.lockfile.contains("[package.metadata]"));
        assert!(pruned.lockfile.contains("sha256:abc"));
        assert!(!pruned.lockfile.contains("name = \"lib\""));
        assert!(!pruned.lockfile.contains("name = \"unused\""));
        assert!(!pruned.lockfile.contains("\"lib\","));
    }

    #[test]
    fn keeps_all_matching_forks() {
        let lock = r#"version = 1
[[package]]
name = "fork"
version = "1.0.0"
source = { registry = "https://one.example" }
[[package]]
name = "fork"
version = "1.0.0"
source = { registry = "https://two.example" }
"#;
        let kept = HashSet::from([UvPackageKey {
            name: "fork".to_string(),
            version: Some("1.0.0".to_string()),
        }]);
        let pruned = uv_prune_lock(lock, &kept, &HashSet::new()).unwrap();
        assert!(pruned.lockfile.contains("https://one.example"));
        assert!(pruned.lockfile.contains("https://two.example"));
    }

    #[test]
    fn pruning_preserves_retained_blocks_and_comments() {
        let lock = r#"# uv lockfile
version = 1
revision = 3

[manifest]
members = [
    # app member
    "app",
    # lib member
    "lib",
]

[[package]]
# retained app block
name = "app"
version = "0.1.0"
# editable source
source = { editable = "packages/app" }

[package.metadata]
requires-dist = [{ name = "dep" }]

[[package]]
name = "lib"
version = "0.1.0"
source = { virtual = "packages/lib" }

[[package]]
name = "dep"
version = "1.0.0"
source = { registry = "https://pypi.org/simple" }
"#;
        let kept = HashSet::from([
            UvPackageKey {
                name: "app".to_string(),
                version: Some("0.1.0".to_string()),
            },
            UvPackageKey {
                name: "dep".to_string(),
                version: Some("1.0.0".to_string()),
            },
        ]);
        let members = HashSet::from(["app".to_string()]);
        let pruned = uv_prune_lock(lock, &kept, &members).unwrap();
        assert!(
            pruned
                .lockfile
                .starts_with("# uv lockfile\nversion = 1\nrevision = 3\n\n")
        );
        assert!(
            pruned
                .lockfile
                .contains("[manifest]\nmembers = [\n    # app member\n    \"app\",\n]\n")
        );
        assert!(pruned.lockfile.contains(
            "[[package]]\n# retained app block\nname = \"app\"\nversion = \"0.1.0\"\n# editable \
             source\nsource = { editable = \"packages/app\" \
             }\n\n[package.metadata]\nrequires-dist = [{ name = \"dep\" }]"
        ));
        assert!(pruned.lockfile.contains(
            "[[package]]\nname = \"dep\"\nversion = \"1.0.0\"\nsource = { registry = \"https://pypi.org/simple\" }"
        ));
        assert!(!pruned.lockfile.contains("name = \"lib\""));
        assert!(!pruned.lockfile.contains("# lib member"));
    }

    #[test]
    fn prunes_real_uv_lock_fixture() {
        let lock =
            include_str!("../../../turborepo-tests/integration/fixtures/uv_monorepo/uv.lock");
        let kept = HashSet::from([UvPackageKey {
            name: "py-lib".to_string(),
            version: Some("0.1.0".to_string()),
        }]);
        let members = HashSet::from(["py-lib".to_string()]);
        let pruned = uv_prune_lock(lock, &kept, &members).unwrap();
        assert_eq!(pruned.members, vec!["py-lib"]);
        assert!(
            pruned
                .lockfile
                .starts_with("version = 1\nrevision = 3\nrequires-python = \">=3.9\"\n")
        );
        assert!(pruned.lockfile.contains("members = [\n    \"py-lib\",\n]"));
        assert!(pruned.lockfile.contains("[[package]]\nname = \"py-lib\""));
        assert!(!pruned.lockfile.contains("name = \"py-app\""));
    }

    #[test]
    fn invalid_lockfiles_report_diagnostics() {
        let error = uv_package_keys("[[package]\nname = \"app\"\n").unwrap_err();
        assert!(matches!(error, Error::ParseDocument(_)));
        let diagnostic = error.to_string();
        assert!(
            diagnostic.contains("Unable to parse uv.lock"),
            "{diagnostic}"
        );
        assert!(
            diagnostic.contains("TOML parse error at line 1"),
            "{diagnostic}"
        );

        let error = uv_package_keys("version = 1\n[package]\nname = \"app\"\n").unwrap_err();
        assert!(matches!(error, Error::MalformedPackageArray));

        let error = uv_package_keys("version = 1\n[[package]]\nversion = \"0.1.0\"\n").unwrap_err();
        assert!(matches!(error, Error::MissingPackageName));
    }
}
