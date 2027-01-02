//! Read-only lock diagnostics before transports, writers or installation state.
use std::collections::BTreeSet;

use miette::Diagnostic;
use turborepo_setup::lock::{Lock, Snapshot};

#[derive(Debug, thiserror::Error, Diagnostic)]
pub enum Error {
    #[error("frozen mode requires turbo.lock")]
    #[diagnostic(help(
        "Run `turbo setup --tools-only` locally and commit turbo.lock, then retry CI."
    ))]
    Missing,
    #[error("turbo.lock declarations changed: {0}")]
    #[diagnostic(help(
        "Run `turbo setup --tools-only` locally and commit the updated turbo.lock, then retry CI."
    ))]
    Drift(String),
}

pub fn matching(snapshot: &Snapshot, lock: &Lock) -> Result<(), super::Error> {
    if lock.matches_native(snapshot.declarations())? {
        return Ok(());
    }
    let mut changed = BTreeSet::new();
    for id in snapshot.declarations().keys().chain(lock.tools().keys()) {
        let current = snapshot
            .declarations()
            .get(id)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let previous = lock
            .tools()
            .get(id)
            .map(|tool| tool.declarations.as_slice())
            .unwrap_or(&[]);
        for declaration in current
            .iter()
            .filter(|d| !previous.contains(d))
            .chain(previous.iter().filter(|d| !current.contains(d)))
        {
            changed.insert(format!(
                "{id}: {}{}",
                declaration.file,
                declaration
                    .field
                    .as_ref()
                    .map(|field| format!(" ({field})"))
                    .unwrap_or_default()
            ));
        }
    }
    Err(Error::Drift(changed.into_iter().collect::<Vec<_>>().join(", ")).into())
}

pub fn frozen(snapshot: &Snapshot) -> Result<(), super::Error> {
    let lock = snapshot.previous_lock().ok_or(Error::Missing)?;
    matching(snapshot, lock)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use std::{fs, path::Path};

    use serde_json::json;
    use turborepo_setup::lock::Snapshot;

    use super::*;

    fn rendered(error: super::super::Error) -> String {
        format!("{:?}", miette::Report::new(error)).replace([' ', '|', '\n', '\r'], "")
    }

    fn write_matching_lock(root: &Path) {
        let digest = "0".repeat(64);
        let lock = json!({
            "schemaVersion": 0,
            "tools": {
                "node": {
                    "adapter": "node",
                    "version": "24.0.0",
                    "declarations": [{"file": ".nvmrc", "request": "24.0.0"}],
                    "installation": {
                        "kind": "managed",
                        "artifacts": {
                            "linux-x64-gnu": {
                                "distribution": {
                                    "url": "https://nodejs.org/dist/v24.0.0/node-v24.0.0-linux-x64.tar.gz",
                                    "sha256": digest,
                                    "format": "tar-gz",
                                    "rootPrefix": "node-v24.0.0-linux-x64",
                                    "executables": {"node": "bin/node"}
                                }
                            }
                        }
                    }
                },
                "pnpm": {
                    "adapter": "pnpm",
                    "version": "10.0.0",
                    "declarations": [{"file": "package.json", "field": "/packageManager", "request": "pnpm@10.0.0"}],
                    "installation": {
                        "kind": "managed",
                        "artifacts": {
                            "any": {
                                "package": {
                                    "url": "https://registry.npmjs.org/pnpm/-/pnpm-10.0.0.tgz",
                                    "sha256": digest,
                                    "format": "tar-gz",
                                    "rootPrefix": "package",
                                    "executables": {"pnpm": "bin/pnpm.cjs"}
                                }
                            }
                        }
                    }
                }
            }
        });
        fs::write(root.join("turbo.lock"), lock.to_string()).unwrap();
    }

    fn repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(".nvmrc"), "24.0.0\n").unwrap();
        fs::write(
            dir.path().join("package.json"),
            r#"{"packageManager":"pnpm@10.0.0"}"#,
        )
        .unwrap();
        dir
    }

    #[test]
    fn frozen_diagnostics_cover_missing_matching_and_declaration_drift() {
        let dir = repo();
        let root = dir.path();

        // Missing lock reports actionable guidance.
        let missing = rendered(frozen(&Snapshot::capture(root).unwrap()).unwrap_err());
        assert!(
            missing.contains("frozenmoderequiresturbo.lock"),
            "{missing}"
        );
        assert!(missing.contains("turbosetup--tools-only"), "{missing}");
        assert!(missing.contains("locally"), "{missing}");
        assert!(missing.contains("committurbo.lock"), "{missing}");

        // Matching lock passes.
        write_matching_lock(root);
        frozen(&Snapshot::capture(root).unwrap()).unwrap();

        // Changed node declaration, changed manager declaration with JSON pointer,
        // removed declaration, and added declaration each report exact file/field
        // provenance and actionable guidance.
        for change in ["node", "manager", "removed", "added"] {
            let dir = repo();
            let root = dir.path();
            write_matching_lock(root);
            let expected = match change {
                "node" => {
                    fs::write(root.join(".nvmrc"), "24.x\n").unwrap();
                    "node: .nvmrc"
                }
                "manager" => {
                    fs::write(
                        root.join("package.json"),
                        r#"{"packageManager":"pnpm@10.1.0"}"#,
                    )
                    .unwrap();
                    "pnpm: package.json (/packageManager)"
                }
                "removed" => {
                    fs::remove_file(root.join(".nvmrc")).unwrap();
                    "node: .nvmrc"
                }
                _ => {
                    fs::write(root.join(".node-version"), "24.0.0\n").unwrap();
                    "node: .node-version"
                }
            };
            let error = frozen(&Snapshot::capture(root).unwrap()).unwrap_err();
            let plain = error.to_string();
            assert!(
                plain.contains(&format!("turbo.lock declarations changed: {expected}")),
                "{change}: {plain}"
            );
            let help = rendered(error);
            assert!(help.contains("turbosetup--tools-only"), "{change}: {help}");
            assert!(help.contains("locally"), "{change}: {help}");
            assert!(
                help.contains("committheupdatedturbo.lock"),
                "{change}: {help}"
            );
        }

        // Multiple simultaneous drifts are sorted deterministically.
        let dir = repo();
        let root = dir.path();
        write_matching_lock(root);
        fs::write(root.join(".nvmrc"), "24.x\n").unwrap();
        fs::write(
            root.join("package.json"),
            r#"{"packageManager":"pnpm@10.1.0"}"#,
        )
        .unwrap();
        let both = frozen(&Snapshot::capture(root).unwrap())
            .unwrap_err()
            .to_string();
        assert_eq!(
            both,
            "turbo.lock declarations changed: node: .nvmrc, pnpm: package.json (/packageManager)"
        );
    }
}
