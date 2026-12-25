//! Every JavaScript lockfile fixture the repository keeps parses through the
//! shared parser and normalizes into a view whose package edges resolve.

use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
};

use turborepo_lockfiles::{diff::ViewTarget, parse_js_named, view};

fn collect(root: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        if entry.file_type().is_ok_and(|t| t.is_dir()) {
            if name != "node_modules" && name != ".git" {
                collect(&path, out);
            }
        } else if matches!(
            name.to_str(),
            Some(
                "pnpm-lock.yaml"
                    | "package-lock.json"
                    | "npm-shrinkwrap.json"
                    | "bun.lock"
                    | "yarn.lock"
                    | "vlt-lock.json"
            )
        ) {
            out.push(path);
        }
    }
}

#[test]
fn every_javascript_lockfile_fixture_normalizes() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut files = Vec::new();
    collect(
        &crates.join("turborepo-trace-testkit/fixtures/lockfile"),
        &mut files,
    );
    collect(&crates.join("../lockfile-tests/fixtures"), &mut files);
    files.sort();
    assert!(files.len() >= 120, "found only {} fixtures", files.len());

    for path in files {
        let label = path.display().to_string();
        let name = path.file_name().unwrap().to_string_lossy();
        let src =
            std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("reading {}: {e}", label));
        let lockfile: Box<dyn turborepo_lockfiles::Lockfile> = if name == "vlt-lock.json" {
            Box::new(
                turborepo_lockfiles::VltLockfile::load(src.as_bytes())
                    .unwrap_or_else(|e| panic!("{}: {e}", label)),
            )
        } else {
            parse_js_named(&name, &src)
                .unwrap_or_else(|e| panic!("{}: {e}", label))
                .unwrap_or_else(|| panic!("{}: not detected as a JavaScript lockfile", label))
        };
        let view = view(&*lockfile).unwrap_or_else(|e| panic!("{}: {e}", label));
        let ids: BTreeSet<&str> = view.packages().iter().map(|p| p.id.as_str()).collect();
        for package in view.packages() {
            for edge in &package.dependencies {
                if let ViewTarget::Package(target) = &edge.target {
                    assert!(
                        ids.contains(target.as_str()),
                        "{}: {} -> {target} is dangling",
                        label,
                        package.id
                    );
                }
            }
        }
        for importer in view.importers() {
            for edge in &importer.dependencies {
                match &edge.target {
                    ViewTarget::Package(target) => assert!(
                        ids.contains(target.as_str()),
                        "{}: {} -> {target} is dangling",
                        label,
                        importer.path
                    ),
                    ViewTarget::Importer(target) => assert!(
                        target.starts_with("..")
                            || view.importers().iter().any(|i| i.path == *target),
                        "{label}: {} -> {target} is missing importer",
                        importer.path
                    ),
                    ViewTarget::Unresolved(_) => {}
                }
            }
        }
    }
}
