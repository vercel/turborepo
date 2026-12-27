#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
};

use crate::common::{combined_output, git, run_turbo, run_turbo_with_env, setup};

fn build(root: &Path) -> String {
    let output = run_turbo(root, &["run", "build", "--output-logs=hash-only"]);
    let text = combined_output(&output);
    assert!(output.status.success(), "{text}");
    text
}

struct BunPatchFixture {
    temp: tempfile::TempDir,
    patch: PathBuf,
    installed: PathBuf,
}

impl BunPatchFixture {
    fn new(future_flag: Option<&str>) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        for directory in ["packages/a", "packages/b", "patches", "node_modules/dep-a"] {
            fs::create_dir_all(root.join(directory)).unwrap();
        }
        fs::write(
            root.join("package.json"),
            r#"{"name":"root","private":true,"packageManager":"bun@1.4.2","workspaces":["packages/*"],"patchedDependencies":{"dep-a@1.1.0":"patches/dep-a.patch"}}"#,
        )
        .unwrap();
        fs::write(
            root.join("bun.lock"),
            r#"{
              "lockfileVersion": 1,
              "workspaces": {
                "": {"name":"root"},
                "packages/a": {"name":"a","dependencies":{"dep-a":"1.1.0"}},
                "packages/b": {"name":"b"}
              },
              "packages": {
                "a": ["a@workspace:packages/a"],
                "b": ["b@workspace:packages/b"],
                "dep-a": ["dep-a@1.1.0", "", {}, "sha512-dep-a"]
              },
              "patchedDependencies": {"dep-a@1.1.0":"patches/dep-a.patch"}
            }"#,
        )
        .unwrap();
        let turbo_json = match future_flag {
            Some(flag) => serde_json::json!({
                "futureFlags": { flag: true },
                "tasks": {"build": {"outputs": ["dist/**"]}}
            }),
            None => serde_json::json!({
                "tasks": {"build": {"outputs": ["dist/**"]}}
            }),
        };
        fs::write(root.join("turbo.json"), turbo_json.to_string()).unwrap();
        fs::write(root.join(".gitignore"), "node_modules\n.turbo\ndist\n").unwrap();
        for name in ["a", "b"] {
            let dependencies = if name == "a" {
                serde_json::json!({"dep-a": "1.1.0"})
            } else {
                serde_json::json!({})
            };
            fs::write(
                root.join(format!("packages/{name}/package.json")),
                serde_json::json!({
                    "name": name,
                    "dependencies": dependencies,
                    "scripts": {"build": "node build.cjs"}
                })
                .to_string(),
            )
            .unwrap();
            let value = if name == "a" {
                "require('dep-a')"
            } else {
                "'unrelated'"
            };
            fs::write(
                root.join(format!("packages/{name}/build.cjs")),
                format!(
                    "const fs = require('fs'); fs.mkdirSync('dist', {{recursive: true}}); \
                     fs.writeFileSync('dist/out.json', JSON.stringify({value}));"
                ),
            )
            .unwrap();
        }
        let patch = root.join("patches/dep-a.patch");
        let installed = root.join("node_modules/dep-a/index.js");
        write_patch_files(&patch, &installed, "P1");
        setup::setup_git(root).unwrap();
        Self {
            temp,
            patch,
            installed,
        }
    }

    fn root(&self) -> &Path {
        self.temp.path()
    }

    fn write_patch(&self, mark: &str) {
        write_patch_files(&self.patch, &self.installed, mark);
    }
}

fn write_patch_files(patch: &Path, installed: &Path, mark: &str) {
    fs::write(
        patch,
        format!(
            "diff --git a/index.js b/index.js\n--- a/index.js\n+++ b/index.js\n@@ -1 +1 \
             @@\n-module.exports = 'original';\n+module.exports = '{mark}';\n"
        ),
    )
    .unwrap();
    fs::write(installed, format!("module.exports = '{mark}';\n")).unwrap();
}

fn task_ids_from_dry_run(output: &std::process::Output) -> BTreeSet<String> {
    assert!(
        output.status.success(),
        "dry run failed: {}",
        combined_output(output)
    );
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    json["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|task| task["taskId"].as_str().unwrap().to_string())
        .collect()
}

fn affected_task_query(root: &Path) -> BTreeSet<String> {
    let query = r#"query { affectedTasks(base: "HEAD~1", head: "HEAD", tasks: ["build"]) { items { fullName } } }"#;
    let output = run_turbo(root, &["query", query]);
    assert!(
        output.status.success(),
        "query failed: {}",
        combined_output(&output)
    );
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    json["data"]["affectedTasks"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|task| task["fullName"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn bun_patch_content_changes_invalidate_only_consumers() {
    let fixture = BunPatchFixture::new(None);
    let root = fixture.root();

    let initial = build(root);
    assert!(initial.contains("0 cached, 2 total"), "{initial}");
    assert_eq!(
        fs::read_to_string(root.join("packages/a/dist/out.json")).unwrap(),
        "\"P1\""
    );
    let warm = build(root);
    assert!(warm.contains("2 cached, 2 total"), "{warm}");
    let lockfile_before = fs::read(root.join("bun.lock")).unwrap();
    let manifest_before = fs::read(root.join("package.json")).unwrap();

    fixture.write_patch("P2");
    let changed = build(root);
    assert!(changed.contains("a:build: cache miss"), "{changed}");
    assert!(changed.contains("b:build: cache hit"), "{changed}");
    assert!(changed.contains("1 cached, 2 total"), "{changed}");
    assert_eq!(
        fs::read_to_string(root.join("packages/a/dist/out.json")).unwrap(),
        "\"P2\""
    );
    assert_eq!(fs::read(root.join("bun.lock")).unwrap(), lockfile_before);
    assert_eq!(
        fs::read(root.join("package.json")).unwrap(),
        manifest_before
    );

    let warm = build(root);
    assert!(warm.contains("2 cached, 2 total"), "{warm}");
    fs::remove_file(&fixture.patch).unwrap();
    let output = run_turbo(root, &["run", "build", "--output-logs=hash-only"]);
    assert!(!output.status.success(), "{}", combined_output(&output));
    assert!(combined_output(&output).contains("patches/dep-a.patch"));
}

#[test]
fn bun_patch_content_change_selects_consuming_workspaces_as_affected() {
    for future_flag in [
        None,
        Some("affectedUsingTaskInputs"),
        Some("filterUsingTasks"),
    ] {
        let fixture = BunPatchFixture::new(future_flag);
        let root = fixture.root();
        fixture.write_patch("P2");
        git(root, &["add", "."]);
        git(
            root,
            &[
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-m",
                "update patch",
                "--quiet",
            ],
        );
        let env = [("TURBO_SCM_BASE", "HEAD~1"), ("TURBO_SCM_HEAD", "HEAD")];
        let output = run_turbo_with_env(root, &["run", "build", "--affected", "--dry=json"], &env);
        let expected = BTreeSet::from(["a#build".to_string()]);
        assert_eq!(
            task_ids_from_dry_run(&output),
            expected,
            "future flag {future_flag:?}: only the workspace consuming the edited Bun patch is \
             affected"
        );
        assert_eq!(
            affected_task_query(root),
            expected,
            "future flag {future_flag:?}: affectedTasks must select the consuming workspace"
        );
    }
}
