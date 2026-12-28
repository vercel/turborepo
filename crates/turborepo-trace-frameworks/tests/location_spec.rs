#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use turborepo_trace_core::{DirCache, Fsx};
use turborepo_trace_frameworks::{
    FrameworkInputs, framework,
    location::{ProjectSpec, Tree, verdict},
};

fn write(root: &Path, rel: &str, content: &str) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, content).unwrap();
}

fn load(repo: &Path, rel: &str) -> FrameworkInputs {
    let cache = Arc::new(DirCache::new());
    cache.confine(repo, []);
    let fs = Fsx::new(cache);
    let jest = framework("jest").unwrap();
    jest.load(&repo.join(rel), &fs)
}

fn repo(name: &str) -> (tempfile::TempDir, PathBuf) {
    let d = tempfile::tempdir().unwrap();
    let root =
        turborepo_trace_core::fs::normalize(&std::fs::canonicalize(d.path()).unwrap()).join(name);
    std::fs::create_dir_all(&root).unwrap();
    (d, root)
}

const HEAD: &str = "const path = require('node:path');\n";

#[test]
fn what_a_config_computes_from_its_own_location_is_kept_exactly() {
    let (_d, root) = repo("checkout");
    write(
        &root,
        "jest.config.js",
        &format!(
            "{HEAD}module.exports = {{\n  rootDir: __dirname,\n  roots: [path.join(__dirname, \
             'src'), path.resolve(__dirname, 'lib')],\n  testMatch: [path.join(__dirname, \
             'src/**/*.test.js'), `${{__dirname}}/lib/**/*.spec.js`],\n  testPathIgnorePatterns: \
             [path.join(__dirname, 'src', 'skip'), '/node_modules/'],\n  \
             modulePathIgnorePatterns: [`${{__dirname}}/lib/gen/`],\n}};\n"
        ),
    );
    write(
        &root,
        "jest.base.js",
        "module.exports = { testPathIgnorePatterns: ['/node_modules/'] };\n",
    );
    write(
        &root,
        "packages/a/jest.config.js",
        &format!(
            "{HEAD}const base = require('../../jest.base');\nmodule.exports = {{\n  ...base,\n  \
             rootDir: __dirname,\n  testRegex: `${{__dirname}}/checks/.*[.]js$`,\n  roots: \
             [path.join(__dirname, 'checks'), path.resolve(__dirname, '..', 'shared')],\n}};\n"
        ),
    );
    for f in [
        "src/a.test.js",
        "src/skip/b.test.js",
        "lib/c.spec.js",
        "lib/gen/d.spec.js",
        "packages/a/checks/one.js",
        "packages/shared/x.js",
    ] {
        write(&root, f, "test('t', () => {});\n");
    }
    let files: Vec<String> = [
        "lib/c.spec.js",
        "lib/gen/d.spec.js",
        "packages/a/checks/one.js",
        "packages/shared/x.js",
        "src/a.test.js",
        "src/skip/b.test.js",
    ]
    .map(str::to_owned)
    .to_vec();
    for (config, tests) in [
        ("jest.config.js", vec!["lib/c.spec.js", "src/a.test.js"]),
        (
            "packages/a/jest.config.js",
            vec!["packages/a/checks/one.js"],
        ),
    ] {
        let inputs = load(&root, config);
        let d = &inputs.projects[0].discovery;
        let (spec, fell_back) = ProjectSpec::of(d).expect("jest keeps a spec");
        assert!(spec.exact(), "{config}: {:?}", spec.configured.inexact);
        let text = spec.to_text();
        assert!(
            !text.contains(root.to_str().unwrap()) && !text.contains("checkout"),
            "{text}"
        );
        let m = d.matcher().rooted(&root);
        let found: Vec<&str> = files
            .iter()
            .map(String::as_str)
            .filter(|f| m.is_test(&root.join(f)))
            .collect();
        assert_eq!(found, tests, "{config}");
        for other in ["/ci/x", "/home/runner/work/app/app", "/a"] {
            let other = Path::new(other);
            let there = spec.applying(fell_back).at(other);
            let m = there.matcher().rooted(other);
            let found: Vec<&str> = files
                .iter()
                .map(String::as_str)
                .filter(|f| m.is_test(&other.join(f)))
                .collect();
            assert_eq!(found, tests, "{config} at {}", other.display());
            let v = verdict(&spec, fell_back, other, &Tree::new(&files));
            assert!(!v.dependent, "{config} at {}", other.display());
        }
        assert!(!verdict(&spec, fell_back, &root, &Tree::new(&files)).dependent);
    }
}

#[test]
fn a_pattern_through_the_checkouts_name_is_not_kept_exactly() {
    let (_d, root) = repo("checkout");
    let at = root.display();
    write(
        &root,
        "spelled/jest.config.js",
        &format!("module.exports = {{ testRegex: '{at}/spelled/checks/.*[.]js$' }};\n"),
    );
    write(
        &root,
        "reenter/jest.config.js",
        &format!(
            "{HEAD}module.exports = {{\n  testMatch: [path.join(__dirname, '..', '..', \
             'checkout', 'reenter', 'checks/**/*.js')],\n}};\n"
        ),
    );
    write(
        &root,
        "named/jest.config.js",
        &format!(
            "{HEAD}module.exports = {{\n  testRegex: path.basename(path.dirname(__dirname)) + \
             '/named/checks/.*[.]js$',\n}};\n"
        ),
    );
    for dir in ["spelled", "reenter", "named"] {
        write(
            &root,
            &format!("{dir}/checks/one.js"),
            "test('t', () => {});\n",
        );
        let inputs = load(&root, &format!("{dir}/jest.config.js"));
        let d = &inputs.projects[0].discovery;
        assert!(
            d.matcher()
                .rooted(&root)
                .is_test(&root.join(format!("{dir}/checks/one.js"))),
            "{dir}"
        );
        let (spec, fell_back) = ProjectSpec::of(d).expect("jest keeps a spec");
        let files = vec![format!("{dir}/checks/one.js")];
        let exact = spec.exact();
        let dependent = verdict(&spec, fell_back, &root, &Tree::new(&files)).dependent;
        assert!(
            !exact || dependent,
            "{dir}: exact {exact}, dependent {dependent}"
        );
    }
}
