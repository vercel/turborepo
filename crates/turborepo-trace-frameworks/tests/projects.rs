#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};

use turborepo_trace_core::{Fsx, fsx};
use turborepo_trace_frameworks::{Framework, jest::Jest, vitest::Vitest};

fn new_fs() -> Fsx {
    Fsx::new(std::sync::Arc::new(turborepo_trace_core::DirCache::new()))
}

fn write(root: &Path, rel: &str, contents: &str) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, contents).unwrap();
}

fn tmp() -> (tempfile::TempDir, PathBuf) {
    let t = tempfile::tempdir().unwrap();
    let r = t.path().canonicalize().unwrap();
    (t, r)
}

fn roots(inputs: &turborepo_trace_frameworks::FrameworkInputs, r: &Path) -> Vec<String> {
    inputs
        .projects
        .iter()
        .map(|p| {
            p.root_dir
                .strip_prefix(r)
                .unwrap_or(&p.root_dir)
                .to_string_lossy()
                .into_owned()
        })
        .collect()
}

#[test]
fn a_jest_config_that_lists_its_own_directory_is_a_project_of_its_own_options() {
    let (_t, r) = tmp();
    write(
        &r,
        "jest.config.js",
        "module.exports = { testMatch: ['**/*.own.js'], projects: ['<rootDir>', \
         '<rootDir>/examples/*'] };\n",
    );
    write(&r, "examples/one/package.json", "{}");
    write(&r, "examples/two/jest.config.js", "module.exports = {};\n");
    let inputs = Jest.load(&r.join("jest.config.js"), &new_fs());
    assert_eq!(roots(&inputs, &r), ["", "examples/one", "examples/two"]);
    let own = serde_json::to_string(&inputs.projects[0].discovery).unwrap();
    assert!(own.contains("*.own.js"), "{own}");
}

#[test]
fn a_projects_glob_that_matches_its_own_config_ends() {
    let (_t, r) = tmp();
    write(
        &r,
        "packages/c/vitest.config.ts",
        "export default { test: { projects: ['../*'] } };\n",
    );
    write(&r, "packages/a/src/a.ts", "export {};\n");
    let inputs = Vitest.load(&r.join("packages/c/vitest.config.ts"), &new_fs());
    assert_eq!(roots(&inputs, &r), ["packages/a", "packages/c"]);
    write(
        &r,
        "packages/c/jest.config.js",
        "module.exports = { projects: ['<rootDir>/../*'] };\n",
    );
    let inputs = Jest.load(&r.join("packages/c/jest.config.js"), &new_fs());
    assert_eq!(roots(&inputs, &r), ["packages/a", "packages/c"]);
}

#[test]
fn configs_that_list_each_other_end() {
    let (_t, r) = tmp();
    write(
        &r,
        "a/jest.config.js",
        "module.exports = { projects: ['<rootDir>/../b'] };\n",
    );
    write(
        &r,
        "b/jest.config.js",
        "module.exports = { projects: ['<rootDir>/../a'] };\n",
    );
    let inputs = Jest.load(&r.join("a/jest.config.js"), &new_fs());
    assert_eq!(roots(&inputs, &r), ["a"]);
}

#[test]
fn the_log_of_a_projects_glob() {
    let (_t, r) = tmp();
    write(
        &r,
        "jest.config.js",
        "module.exports = { projects: ['<rootDir>/packages/*'] };\n",
    );
    write(&r, "packages/a/jest.config.js", "module.exports = {};\n");
    write(&r, "packages/b/package.json", r#"{"name":"b"}"#);
    write(&r, "packages/b/src/deep/x.js", "");
    let (inputs, log) = fsx::with_log(|| Jest.load(&r.join("jest.config.js"), &new_fs()));
    assert_eq!(roots(&inputs, &r), ["packages/a", "packages/b"]);
    let rel = |p: &Path| p.strip_prefix(&r).unwrap().to_string_lossy().into_owned();
    let listed: Vec<(String, &str)> = log
        .listed
        .iter()
        .map(|(d, p)| (rel(d), p.as_str()))
        .collect();
    assert!(listed.contains(&("packages".into(), "*")), "{listed:?}");
    assert!(
        listed.contains(&("packages/b".into(), "**/__mocks__/**")),
        "{listed:?}"
    );
    assert!(
        !listed.iter().any(|(_, p)| *p == "**"),
        "no listing of everything: {listed:?}"
    );
    let asked: Vec<String> = log.asked.iter().map(|p| rel(p)).collect();
    for p in [
        "packages/a",
        "packages/a/jest.config.js",
        "packages/b",
        "packages/b/package.json",
        "packages/b/jest.config.js",
        "packages/b/jest.config.ts",
    ] {
        assert!(asked.iter().any(|a| a == p), "{p} in {asked:?}");
    }
}

#[test]
fn the_choice_of_a_discovery_is_a_part_of_the_log() {
    let (_t, r) = tmp();
    write(
        &r,
        "jest.config.js",
        "const shared = require(process.env.SHARED);\nmodule.exports = { testMatch: \
         ['**/*.spec.js'], verbose: shared.verbose };\n",
    );
    write(&r, "src/a.test.js", "");
    let load = || fsx::with_log(|| Jest.load(&r.join("jest.config.js"), &new_fs()));
    let (inputs, log) = load();
    let choice = inputs.projects[0]
        .discovery
        .choice
        .as_deref()
        .expect("a choice");
    assert!(choice.fell_back, "no file matches the configured patterns");
    assert!(
        !log.listed.iter().any(|(_, p)| p == "**"),
        "the walks are no part of the load itself: {:?}",
        log.listed
    );
    let (_, part) = log
        .parts
        .iter()
        .find(|(name, _)| *name == choice.part)
        .expect("the part");
    assert!(
        part.listed.contains(&(r.clone(), "**".to_owned())),
        "{part:?}"
    );
    let m = inputs.projects[0].discovery.matcher();
    let other = choice.other.matcher();
    let t = r.join("src/a.test.js");
    assert!(m.is_test(&t) && !other.is_test(&t));
    assert!(choice.decides(m.is_test(&t), other.is_test(&t)));
    write(&r, "src/b.spec.js", "");
    let (inputs, _) = load();
    let choice = inputs.projects[0]
        .discovery
        .choice
        .as_deref()
        .expect("a choice");
    assert!(
        !choice.fell_back,
        "{}\n{}",
        serde_json::to_string(&inputs.projects[0].discovery).unwrap(),
        serde_json::to_string(&choice.other).unwrap()
    );
    let m = inputs.projects[0].discovery.matcher();
    let other = choice.other.matcher();
    let (spec, test) = (r.join("src/b.spec.js"), r.join("src/a.test.js"));
    assert!(m.is_test(&spec) && !m.is_test(&test));
    assert!(!choice.decides(m.is_test(&spec), other.is_test(&spec)));
    assert!(choice.decides(m.is_test(&test), other.is_test(&test)));
}

#[test]
fn a_discovery_that_can_match_nothing_is_no_choice() {
    let (_t, r) = tmp();
    write(
        &r,
        "jest.config.js",
        "module.exports = { ...require(process.env.SHARED), testMatch: ['**/*.spec.js'] };\n",
    );
    write(&r, "src/a.test.js", "");
    write(&r, "src/b.spec.js", "");
    let inputs = Jest.load(&r.join("jest.config.js"), &new_fs());
    let d = &inputs.projects[0].discovery;
    let choice = d.choice.as_deref().expect("a choice");
    assert!(choice.fell_back && !choice.configured_can_match);
    let (m, other) = (d.matcher(), choice.other.matcher());
    for f in ["src/a.test.js", "src/b.spec.js", "src/c.js"] {
        let f = r.join(f);
        assert!(!choice.decides(m.is_test(&f), other.is_test(&f)), "{f:?}");
    }
}

#[cfg(unix)]
#[test]
fn the_log_has_the_links_a_real_path_crossed() {
    let (_t, r) = tmp();
    write(
        &r,
        "jest.config.js",
        "const path = require('path');\nmodule.exports = { moduleNameMapper: { '^@lib/(.*)$': \
         path.resolve(require('fs').realpathSync(path.resolve(__dirname, 'src/linked')), '$1') } \
         };\n",
    );
    write(&r, "src/real/x.js", "");
    turborepo_trace_core::os::symlink("real", r.join("src/linked")).unwrap();
    let cache = std::sync::Arc::new(turborepo_trace_core::DirCache::new());
    let fs = Fsx::new(cache);
    let (inputs, log) = fsx::with_log(|| Jest.load(&r.join("jest.config.js"), &fs));
    let p = &inputs.projects[0];
    assert!(p.uncertainties.is_empty(), "{:?}", p.uncertainties);
    assert_eq!(
        p.resolution.apply("@lib/x").expect("mapped").requests,
        [r.join("src/real/x").to_string_lossy().into_owned()]
    );
    assert_eq!(log.links, [r.join("src/linked")]);
}

#[cfg(unix)]
fn linked_tree(r: &Path, config: &str) {
    for dir in ["packages/y", "elsewhere/x", "elsewhere/x/deep/z"] {
        write(r, &format!("{dir}/{config}"), "module.exports = {};\n");
        write(r, &format!("{dir}/package.json"), "{}");
    }
    turborepo_trace_core::os::symlink("../elsewhere/x", r.join("packages/x")).unwrap();
}

#[cfg(unix)]
#[test]
fn a_glob_goes_through_a_link_as_the_runner_s_library_does() {
    use fsx::Links;
    let (_t, r) = tmp();
    linked_tree(&r, "jest.config.js");
    let fs = std::sync::Arc::new(turborepo_trace_core::DirCache::new());
    let rel = |ps: Vec<PathBuf>| -> Vec<String> {
        let mut out: Vec<String> = ps
            .iter()
            .map(|p| p.strip_prefix(&r).unwrap().to_string_lossy().into_owned())
            .collect();
        out.sort();
        out
    };
    let glob = |pattern: &str, dirs: bool, links: Links| {
        let abs = r.join(pattern);
        let handle = Fsx::new(std::sync::Arc::clone(&fs));
        rel(handle.expand_glob(&abs.to_string_lossy(), dirs, links))
    };
    let files = "packages/*/jest.config.js";
    let both = ["packages/x/jest.config.js", "packages/y/jest.config.js"];
    assert_eq!(glob(files, false, Links::NodeGlob), both);
    assert_eq!(glob(files, false, Links::Follow), both);
    assert_eq!(
        glob(files, false, Links::Skip),
        ["packages/y/jest.config.js"]
    );
    let deep = "pack*/**/jest.config.js";
    assert_eq!(glob(deep, false, Links::NodeGlob), both);
    assert_eq!(
        glob(deep, false, Links::Follow),
        [
            "packages/x/deep/z/jest.config.js",
            "packages/x/jest.config.js",
            "packages/y/jest.config.js"
        ]
    );
    assert_eq!(
        glob(deep, false, Links::Skip),
        ["packages/y/jest.config.js"]
    );
    for links in [Links::NodeGlob, Links::Follow, Links::Skip] {
        assert_eq!(
            glob("packages/*", true, links),
            ["packages/x", "packages/y"],
            "{links:?}"
        );
    }
    assert_eq!(
        glob("packages/**/z", true, Links::Follow),
        ["packages/x/deep/z"]
    );
    assert!(glob("packages/**/z", true, Links::NodeGlob).is_empty());
    assert_eq!(
        glob("packages/*/deep/**", true, Links::NodeGlob),
        ["packages/x/deep/z"],
        "a plain segment entered the link: the `**` after it is below real directories"
    );
}

#[cfg(unix)]
#[test]
fn a_walk_through_a_link_logs_the_link_and_the_directories_behind_it() {
    let (_t, r) = tmp();
    linked_tree(&r, "jest.config.js");
    let cache = std::sync::Arc::new(turborepo_trace_core::DirCache::new());
    let fs = Fsx::new(cache);
    let pattern = r.join("pack*/**/jest.config.js");
    let (found, log) =
        fsx::with_log(|| fs.expand_glob(&pattern.to_string_lossy(), false, fsx::Links::Follow));
    assert_eq!(found.len(), 3, "{found:?}");
    let rel = |p: &Path| p.strip_prefix(&r).unwrap().to_string_lossy().into_owned();
    let asked: Vec<String> = log.asked.iter().map(|p| rel(p)).collect();
    assert!(asked.iter().any(|a| a == "packages/x"), "{asked:?}");
    let listed: Vec<(String, &str)> = log
        .listed
        .iter()
        .map(|(d, p)| (rel(d), p.as_str()))
        .collect();
    for dir in ["elsewhere/x", "elsewhere/x/deep", "elsewhere/x/deep/z"] {
        assert!(listed.contains(&(dir.to_owned(), "*")), "{dir}: {listed:?}");
    }
    assert!(log.links.contains(&r.join("packages/x")), "{:?}", log.links);
    assert!(
        !listed.contains(&("packages/y".to_owned(), "*")),
        "a real directory is covered by the listing of the pattern: {listed:?}"
    );
}

#[cfg(unix)]
#[test]
fn a_linked_directory_in_a_jest_projects_glob() {
    let (_t, r) = tmp();
    linked_tree(&r, "jest.config.js");
    let load = |projects: &str| {
        write(
            &r,
            "jest.config.js",
            &format!("module.exports = {{ projects: ['<rootDir>/{projects}'] }};\n"),
        );
        let cache = std::sync::Arc::new(turborepo_trace_core::DirCache::new());
        let fs = Fsx::new(cache);
        roots(&Jest.load(&r.join("jest.config.js"), &fs), &r)
    };
    assert_eq!(
        load("packages/*/jest.config.js"),
        ["packages/x", "packages/y"]
    );
    assert_eq!(load("packages/*"), ["packages/y"]);
    assert_eq!(
        load("packages/**/jest.config.js"),
        ["packages/x", "packages/y"],
        "a `**` ends at the link"
    );
}

#[cfg(unix)]
#[test]
fn a_linked_directory_in_a_vitest_projects_glob() {
    let (_t, r) = tmp();
    linked_tree(&r, "vitest.config.js");
    let load = |projects: &str| {
        write(
            &r,
            "vitest.config.js",
            &format!("export default {{ test: {{ projects: ['{projects}'] }} }};\n"),
        );
        let cache = std::sync::Arc::new(turborepo_trace_core::DirCache::new());
        let fs = Fsx::new(cache);
        let mut found = roots(&Vitest.load(&r.join("vitest.config.js"), &fs), &r);
        found.sort();
        found
    };
    assert_eq!(
        load("packages/*/vitest.config.js"),
        ["packages/x", "packages/y"]
    );
    assert_eq!(load("packages/*"), ["packages/x", "packages/y"]);
    assert_eq!(
        load("packages/**/vitest.config.js"),
        ["packages/x", "packages/x/deep/z", "packages/y"]
    );
}
