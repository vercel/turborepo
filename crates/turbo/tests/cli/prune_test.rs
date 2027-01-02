#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

use std::{fs, path::Path};

use crate::common::{combined_output, run_turbo, setup};

fn ls_dir(dir: &Path) -> Vec<String> {
    let mut entries: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
        .collect();
    entries.sort();
    entries
}

fn prune_retained_packages(stdout: &str) -> Vec<String> {
    let mut packages: Vec<String> = stdout
        .lines()
        .filter_map(|line| line.strip_prefix(" - Added ").map(str::to_string))
        .collect();
    packages.sort();
    packages
}

#[test]
fn test_prune_production_docker_excludes_dev_dependencies() {
    let tempdir = tempfile::tempdir().unwrap();
    setup::setup_integration_test(
        tempdir.path(),
        "monorepo_with_root_dep",
        "pnpm@7.25.1",
        false,
    )
    .unwrap();

    let output = run_turbo(
        tempdir.path(),
        &["prune", "web", "--production", "--docker"],
    );
    assert!(
        output.status.success(),
        "prune --production --docker failed: {}",
        combined_output(&output)
    );
    assert_eq!(
        prune_retained_packages(&String::from_utf8_lossy(&output.stdout)),
        vec!["shared".to_string(), "web".to_string()]
    );

    let full_packages = ls_dir(&tempdir.path().join("out/full/packages"));
    assert_eq!(full_packages, vec!["shared".to_string()]);
    assert!(!tempdir.path().join("out/full/packages/util").exists());

    let json_packages = ls_dir(&tempdir.path().join("out/json/packages"));
    assert_eq!(json_packages, vec!["shared".to_string()]);
    assert!(!tempdir.path().join("out/json/packages/util").exists());
}

#[cfg(unix)]
#[test]
fn test_prune_rejects_patch_symlink_parent_traversal() {
    for fixture in ["npm_patches", "monorepo_with_root_dep"] {
        for docker in [false, true] {
            let tempdir = tempfile::tempdir().unwrap();
            let dir = tempdir.path();
            setup::copy_fixture(fixture, dir).unwrap();
            let outside = tempfile::tempdir().unwrap();
            fs::create_dir(outside.path().join("child")).unwrap();
            let secret = outside.path().join("host.patch");
            fs::write(&secret, "host contents must not be exported\n").unwrap();
            std::os::unix::fs::symlink(outside.path().join("child"), dir.join("patches/link"))
                .unwrap();
            fs::write(dir.join("patches/host.patch"), "repository decoy\n").unwrap();
            let malicious_path = "patches/link/../host.patch";
            let lockfile = if fixture == "npm_patches" {
                "package-lock.json"
            } else {
                "pnpm-lock.yaml"
            };
            for name in ["package.json", lockfile] {
                let path = dir.join(name);
                let contents = fs::read_to_string(&path).unwrap();
                fs::write(
                    path,
                    contents.replace("patches/is-number@7.0.0.patch", malicious_path),
                )
                .unwrap();
            }
            let mut args = vec!["prune", "web"];
            if docker {
                args.push("--docker");
            }
            let output = run_turbo(dir, &args);
            let output_text = combined_output(&output);
            assert!(
                !output.status.success(),
                "unexpected success: {output_text}"
            );
            assert!(
                output_text.contains("Invalid patched dependency path"),
                "unexpected output: {output_text}"
            );
            for root in ["out", "out/full", "out/json"] {
                assert!(!dir.join(root).join("patches/host.patch").exists());
            }
            assert_eq!(
                fs::read_to_string(secret).unwrap(),
                "host contents must not be exported\n"
            );
        }
    }
}

#[cfg(unix)]
#[test]
fn test_prune_copies_patch_to_validated_destination() {
    for docker in [false, true] {
        let tempdir = tempfile::tempdir().unwrap();
        let dir = tempdir.path();
        setup::copy_fixture("npm_patches", dir).unwrap();
        fs::create_dir_all(dir.join("internal/child")).unwrap();
        fs::write(dir.join("internal/actual.patch"), "canonical source\n").unwrap();
        fs::write(dir.join("patches/actual.patch"), "lexical decoy\n").unwrap();
        std::os::unix::fs::symlink("../internal/child", dir.join("patches/link")).unwrap();
        let patch_path = "patches/link/../actual.patch";
        for name in ["package.json", "package-lock.json"] {
            let path = dir.join(name);
            let contents = fs::read_to_string(&path).unwrap();
            fs::write(
                path,
                contents.replace("patches/is-number@7.0.0.patch", patch_path),
            )
            .unwrap();
        }

        let outside = tempfile::tempdir().unwrap();
        fs::create_dir(outside.path().join("child")).unwrap();
        let host_file = outside.path().join("actual.patch");
        fs::write(&host_file, "host file must not be overwritten\n").unwrap();
        let roots = if docker {
            vec!["out/full", "out/json"]
        } else {
            vec!["out"]
        };
        for root in &roots {
            let patches = dir.join(root).join("patches");
            fs::create_dir_all(&patches).unwrap();
            std::os::unix::fs::symlink(outside.path().join("child"), patches.join("link")).unwrap();
        }
        let mut args = vec!["prune", "web"];
        if docker {
            args.push("--docker");
        }
        let output = run_turbo(dir, &args);
        assert!(output.status.success(), "{}", combined_output(&output));
        for root in roots {
            assert_eq!(
                fs::read_to_string(dir.join(root).join("patches/actual.patch")).unwrap(),
                "canonical source\n"
            );
        }
        assert_eq!(
            fs::read_to_string(host_file).unwrap(),
            "host file must not be overwritten\n"
        );
    }
}

#[test]
fn test_prune_rejects_patch_paths_with_parent_dir() {
    let tempdir = tempfile::tempdir().unwrap();
    setup::copy_fixture("monorepo_with_root_dep", tempdir.path()).unwrap();

    let outside_dir = tempfile::tempdir_in(tempdir.path().parent().unwrap()).unwrap();
    let outside_dir_name = outside_dir
        .path()
        .file_name()
        .unwrap()
        .to_string_lossy()
        .to_string();
    let outside_patch_name = "outside.patch";
    let malicious_patch_path = format!("../{outside_dir_name}/{outside_patch_name}");
    fs::write(
        outside_dir.path().join(outside_patch_name),
        "outside repo\n",
    )
    .unwrap();

    let lockfile_path = tempdir.path().join("pnpm-lock.yaml");
    let lockfile = fs::read_to_string(&lockfile_path).unwrap();
    fs::write(
        &lockfile_path,
        lockfile.replace("patches/is-number@7.0.0.patch", &malicious_patch_path),
    )
    .unwrap();

    let package_json_path = tempdir.path().join("package.json");
    let package_json = fs::read_to_string(&package_json_path).unwrap();
    fs::write(
        &package_json_path,
        package_json.replace("patches/is-number@7.0.0.patch", &malicious_patch_path),
    )
    .unwrap();

    let output = run_turbo(tempdir.path(), &["prune", "web"]);
    let combined_output = combined_output(&output);

    assert!(!output.status.success());
    assert!(
        combined_output.contains("Invalid patched dependency path"),
        "unexpected output: {combined_output}"
    );
    assert!(
        !tempdir
            .path()
            .join(&outside_dir_name)
            .join(outside_patch_name)
            .exists()
    );
}

#[test]
fn test_prune_allows_patch_paths_with_non_escaping_parent_dir() {
    let tempdir = tempfile::tempdir().unwrap();
    setup::copy_fixture("monorepo_with_root_dep", tempdir.path()).unwrap();

    let patch_path = "patches/../patches/is-number@7.0.0.patch";
    let lockfile_path = tempdir.path().join("pnpm-lock.yaml");
    let lockfile = fs::read_to_string(&lockfile_path).unwrap();
    fs::write(
        &lockfile_path,
        lockfile.replace("patches/is-number@7.0.0.patch", patch_path),
    )
    .unwrap();

    let package_json_path = tempdir.path().join("package.json");
    let package_json = fs::read_to_string(&package_json_path).unwrap();
    fs::write(
        &package_json_path,
        package_json.replace("patches/is-number@7.0.0.patch", patch_path),
    )
    .unwrap();

    let output = run_turbo(tempdir.path(), &["prune", "web"]);

    assert!(
        output.status.success(),
        "prune failed: {}",
        combined_output(&output)
    );
    assert!(
        tempdir
            .path()
            .join("out/patches/is-number@7.0.0.patch")
            .exists()
    );
}

#[test]
fn test_prune_respects_root_gitignore_in_workspaces() {
    let tempdir = tempfile::tempdir().unwrap();
    setup::setup_integration_test(
        tempdir.path(),
        "monorepo_with_root_dep",
        "pnpm@7.25.1",
        false,
    )
    .unwrap();

    fs::write(tempdir.path().join(".gitignore"), "node_modules\n").unwrap();

    let nested_node_modules = tempdir.path().join("packages/shared/node_modules/dep");
    fs::create_dir_all(&nested_node_modules).unwrap();
    fs::write(
        nested_node_modules.join("index.js"),
        "module.exports = {};\n",
    )
    .unwrap();
    fs::remove_dir_all(tempdir.path().join(".git")).unwrap();

    let output = run_turbo(
        tempdir.path(),
        &["prune", "web", "--docker", "--use-gitignore"],
    );
    assert!(
        output.status.success(),
        "prune failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !tempdir
            .path()
            .join("out/full/packages/shared/node_modules")
            .exists(),
        "root node_modules ignore should apply to copied workspace package"
    );
    assert!(
        tempdir
            .path()
            .join("out/full/packages/shared/package.json")
            .exists(),
        "workspace package contents should still be copied"
    );
}

#[test]
fn test_prune_composable_config() {
    let tempdir = tempfile::tempdir().unwrap();
    setup::setup_integration_test(
        tempdir.path(),
        "monorepo_with_root_dep",
        // pnpm 7.25's bundled fetch fails on current Node (ERR_INVALID_THIS)
        // when it downloads, and this fixture installs a registry package.
        "pnpm@7.33.7",
        true,
    )
    .unwrap();
    fs::write(tempdir.path().join(".gitignore"), "node_modules/\n").unwrap();

    let output = run_turbo(tempdir.path(), &["prune", "docs"]);
    assert!(output.status.success(), "{}", combined_output(&output));

    let output = run_turbo(&tempdir.path().join("out"), &["run", "new-task"]);
    assert!(output.status.success(), "{}", combined_output(&output));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("docs:new-task:"));
    assert!(stdout.contains("building"));
    assert!(stdout.contains("1 successful, 1 total"));
}

/// The read-only file is the observable for "copied once per destination":
/// re-copying the same source over an existing read-only destination file
/// fails with `EACCES`, so a prune that duplicates shared `file:` dependency
/// copies cannot succeed.
fn setup_shared_file_dependency(dir: &Path) {
    let vendored_lib = dir.join("vendored/sdk/lib");
    fs::write(vendored_lib.join(".gitignore"), "ignored.txt\n").unwrap();
    fs::write(
        vendored_lib.join("ignored.txt"),
        "this file is gitignored and must not be copied\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(
            vendored_lib.join("readonly.txt"),
            fs::Permissions::from_mode(0o444),
        )
        .unwrap();
        std::os::unix::fs::symlink("index.js", vendored_lib.join("link.js")).unwrap();
    }
}

fn assert_shared_file_dependency_copied(root: &Path, vendored_dir: &Path) {
    for file in [
        "package.json",
        "lib/index.js",
        "lib/data.txt",
        "lib/readonly.txt",
    ] {
        let expected = fs::read_to_string(root.join("vendored/sdk").join(file)).unwrap();
        let copied = fs::read_to_string(vendored_dir.join("vendored/sdk").join(file))
            .unwrap_or_else(|error| {
                panic!("missing {file} in {}: {error}", vendored_dir.display())
            });
        assert_eq!(copied, expected, "{file} should match the source");
    }

    assert!(
        !vendored_dir.join("vendored/sdk/lib/ignored.txt").exists(),
        "gitignored vendored file should not be copied into {}",
        vendored_dir.display()
    );
    assert!(vendored_dir.join("vendored/sdk/lib/.gitignore").exists());

    #[cfg(unix)]
    {
        let link = vendored_dir.join("vendored/sdk/lib/link.js");
        assert!(
            link.symlink_metadata().unwrap().file_type().is_symlink(),
            "vendored symlink should be copied as a symlink"
        );
        assert_eq!(fs::read_link(&link).unwrap(), Path::new("index.js"));
    }

    assert!(
        vendored_dir.join("vendored/other/asset.txt").exists(),
        "single-workspace file: dependency should be copied into {}",
        vendored_dir.display()
    );
}

#[test]
fn test_prune_docker_copies_shared_file_dependency_once_per_destination() {
    let tempdir = tempfile::tempdir().unwrap();
    setup::setup_integration_test(
        tempdir.path(),
        "monorepo_with_shared_file_deps",
        "pnpm@7.25.1",
        false,
    )
    .unwrap();
    setup_shared_file_dependency(tempdir.path());

    let output = run_turbo(tempdir.path(), &["prune", "web", "docs", "--docker"]);
    assert!(
        output.status.success(),
        "prune --docker failed: {}",
        combined_output(&output)
    );

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Added web"));
    assert!(stdout.contains("Added docs"));

    let out = tempdir.path().join("out");
    for destination in ["full", "json"] {
        assert_shared_file_dependency_copied(tempdir.path(), &out.join(destination));
    }
    for destination in ["full", "json"] {
        for app in ["web", "docs"] {
            assert!(out.join(destination).join("apps").join(app).exists());
        }
    }
}

#[test]
fn test_prune_copies_shared_file_dependency() {
    let tempdir = tempfile::tempdir().unwrap();
    setup::setup_integration_test(
        tempdir.path(),
        "monorepo_with_shared_file_deps",
        "pnpm@7.25.1",
        false,
    )
    .unwrap();
    setup_shared_file_dependency(tempdir.path());

    let output = run_turbo(tempdir.path(), &["prune", "web", "docs"]);
    assert!(
        output.status.success(),
        "prune failed: {}",
        combined_output(&output)
    );

    assert_shared_file_dependency_copied(tempdir.path(), &tempdir.path().join("out"));
    assert!(tempdir.path().join("out/apps/web").exists());
    assert!(tempdir.path().join("out/apps/docs").exists());
}
