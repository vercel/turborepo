#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::{path::Path, process::Command};

use crate::support;

fn write(root: &Path, rel: &str, content: &str) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, content).unwrap();
}

fn ok(root: &Path, args: &[&str]) -> String {
    let o = Command::new(support::harness())
        .args(args)
        .current_dir(root)
        .output()
        .expect("run the harness");
    assert!(
        o.status.success(),
        "harness {args:?} failed: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    String::from_utf8(o.stdout).unwrap()
}

fn affected(root: &Path, changed: &[&str]) -> Vec<String> {
    let mut args = vec!["affected", "--tests", "jest", "--no-refresh"];
    for c in changed {
        args.push("--changed");
        args.push(c);
    }
    ok(root, &args).lines().map(str::to_owned).collect()
}

fn explain(root: &Path, changed: &str, entry: &str) -> String {
    ok(
        root,
        &[
            "affected",
            "--no-refresh",
            "--changed",
            changed,
            "--explain",
            entry,
        ],
    )
}

fn detector_test(suffix: &str) -> String {
    format!(
        "const fs = require('fs');\nconst path = require('path');\nconst {{ listed }} = \
         require('./listed');\nconst root = path.join(__dirname, '..', '..');\nconst fixture = \
         path.join(__dirname, 'fixtures', 'mono');\nfunction load(dir, names) {{\n\x20 return \
         names.map((n) => fs.readFileSync(path.join(dir, n{suffix}), \
         'utf8'));\n}}\ntest('detect', () => {{\n\x20 load(fixture, listed(fixture));\n\x20 \
         load(root, listed(root));\n}});\n"
    )
}

fn detector_repo() -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    let r = d.path();
    write(r, "package.json", r#"{"name":"r","version":"1.0.0"}"#);
    write(r, "jest.config.js", "module.exports = {};\n");
    write(r, "pkg/test/fixtures/mono/a.json", "{}\n");
    write(r, "pkg/test/fixtures/mono/app/package.json", "{}\n");
    for p in ["aa", "bb", "cc", "zz"] {
        write(r, &format!("{p}/package.json"), "{}\n");
    }
    write(r, "zz/late.txt", "late\n");
    write(
        r,
        "pkg/test/listed.js",
        "exports.listed = (dir) => JSON.parse(process.env['NAMES_' + dir.length] || '[]');\n",
    );
    write(r, "pkg/test/detect.test.js", &detector_test(""));
    write(
        r,
        "pkg/test/manifests.test.js",
        &detector_test(", 'package.json'"),
    );
    write(r, "pkg/src/plain.js", "module.exports = 1;\n");
    write(
        r,
        "pkg/test/plain.test.js",
        "require('../src/plain');\ntest('plain', () => {});\n",
    );
    d
}

#[test]
fn a_later_alternative_keeps_its_record() {
    let d = detector_repo();
    let r = d.path();
    ok(r, &["graph", "build", "--max-glob", "2"]);
    let open = "pkg/test/detect.test.js";
    let covered = "pkg/test/manifests.test.js";

    assert_eq!(
        affected(r, &["pkg/test/fixtures/mono/app/package.json"]),
        [open, covered]
    );
    assert_eq!(affected(r, &["zz/package.json"]), [open, covered]);
    let ex = explain(r, "zz/package.json", covered);
    assert!(
        ex.contains(
            "zz/package.json (inside the scope {*/package.json,*/**/*/package.json} of a covered \
             uncertainty) at pkg/test/manifests.test.js"
        ),
        "{ex}"
    );
    assert_eq!(affected(r, &["zz/late.txt"]), [open]);
    assert!(
        ex.contains("covered pkg/test/manifests.test.js:7 pattern_too_broad"),
        "{ex}"
    );
    let ex = explain(r, "zz/late.txt", open);
    assert!(
        ex.starts_with("affected pkg/test/detect.test.js: ") && ex.contains("pattern_too_broad"),
        "{ex}"
    );
    assert!(
        !affected(r, &["zz/late.txt"]).contains(&"pkg/test/plain.test.js".to_owned()),
        "plain"
    );
    assert!(affected(r, &["pkg/src/plain.js"]).contains(&"pkg/test/plain.test.js".to_owned()));
    let json: serde_json::Value = serde_json::from_str(&ok(
        r,
        &[
            "affected",
            "--tests",
            "jest",
            "--no-refresh",
            "--changed",
            "zz/late.txt",
            "--format",
            "json",
        ],
    ))
    .unwrap();
    let count = |k: &str| json["uncertainty"][k].as_u64().unwrap();
    assert_eq!(count("open") + count("covered"), 2, "{json}");
    assert!(count("covered") >= 1, "{json}");
}

fn affected_status(root: &Path, status: &str, path: &str) -> Vec<String> {
    let list = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(list.path(), format!("{status}\t{path}\n")).unwrap();
    let out = ok(
        root,
        &[
            "affected",
            "--tests",
            "jest",
            "--no-refresh",
            "--changed-from",
            list.path().to_str().unwrap(),
        ],
    );
    out.lines().map(str::to_owned).collect()
}

fn data_test(name: &str, body: &str) -> String {
    let body = body.replace('P', "path.join(__dirname, '..', 'data', f)");
    format!(
        "const fs = require('fs');\nconst path = require('path');\ntest('{name}', () => {{\n\x20 \
         for (const f of fs.readdirSync(path.join(__dirname, '..', 'data'))) {{\n{body}\x20 \
         }}\n}});\n"
    )
}

#[test]
fn names_only_references_ignore_edits_past_the_limit() {
    let d = tempfile::tempdir().unwrap();
    let r = d.path();
    write(r, "package.json", r#"{"name":"r","version":"1.0.0"}"#);
    write(r, "jest.config.js", "module.exports = {};\n");
    for f in ["a", "b", "c", "d"] {
        write(r, &format!("data/{f}.txt"), f);
    }
    write(r, "other/x.txt", "x");
    write(
        r,
        "test/kinds.test.js",
        &data_test(
            "kinds",
            "    const st = fs.statSync(P);\n    if (st.isDirectory()) continue;\n    \
             expect(fs.existsSync(P)).toBe(true);\n",
        ),
    );
    write(
        r,
        "test/sizes.test.js",
        &data_test(
            "sizes",
            "    const st = fs.statSync(P);\n    expect(st.size).toBeLessThan(100);\n",
        ),
    );
    write(
        r,
        "test/contents.test.js",
        &data_test(
            "contents",
            "    expect(fs.readFileSync(P, 'utf8')).toBeTruthy();\n",
        ),
    );
    ok(r, &["graph", "build", "--max-glob", "2"]);
    let all = [
        "test/contents.test.js",
        "test/kinds.test.js",
        "test/sizes.test.js",
    ];
    let reads = ["test/contents.test.js", "test/sizes.test.js"];

    assert_eq!(affected_status(r, "M", "data/d.txt"), reads, "edit");
    write(r, "data/e.txt", "e");
    assert_eq!(affected_status(r, "A", "data/e.txt"), all, "add");
    assert_eq!(affected(r, &["data/e.txt"]), all, "--changed of a new file");
    assert_eq!(affected_status(r, "D", "data/d.txt"), all, "delete");
    assert!(affected_status(r, "M", "other/x.txt").is_empty());
    assert!(affected_status(r, "A", "other/y.txt").is_empty());

    let ex = explain(r, "other/x.txt", "test/kinds.test.js");
    assert!(ex.starts_with("unaffected test/kinds.test.js"), "{ex}");
    assert!(
        !ex.contains("pattern_too_broad"),
        "no scope is needed: {ex}"
    );
    let ex = explain(r, "other/x.txt", "test/sizes.test.js");
    assert!(
        ex.contains("covered test/sizes.test.js:5 pattern_too_broad (scope data/**)"),
        "{ex}"
    );
    let json: serde_json::Value = serde_json::from_str(&ok(
        r,
        &[
            "affected",
            "--tests",
            "jest",
            "--no-refresh",
            "--changed",
            "other/x.txt",
            "--format",
            "json",
        ],
    ))
    .unwrap();
    assert_eq!(json["uncertainty"]["open"], 0, "{json}");
    assert_eq!(json["uncertainty"]["covered"], 2, "{json}");
}
