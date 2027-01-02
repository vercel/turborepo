#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use proptest::{prelude::*, test_runner::contextualize_config};
use turborepo_trace_core::Language;
use turborepo_trace_store::{
    Externals, Graph, GraphOptions,
    artifact::{self, ArtifactError, Header, PackOptions},
    build,
};

const DEFAULT_CASES: u32 = 8;
const EXTENDED_CASES: u32 = 48;

fn proptest_config(cases: u32) -> ProptestConfig {
    contextualize_config(ProptestConfig {
        cases,
        source_file: Some(file!()),
        ..ProptestConfig::default()
    })
}

fn langs() -> Vec<Arc<dyn Language>> {
    vec![Arc::new(turborepo_trace_lang_js::JsLanguage)]
}

fn write(root: &Path, rel: &str, contents: &str) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, contents).unwrap();
}

fn symlink(root: &Path, target: &str, link: &str) {
    let l = root.join(link);
    std::fs::create_dir_all(l.parent().unwrap()).unwrap();
    let _ = std::fs::remove_file(&l);
    turborepo_trace_core::os::symlink(target, l).unwrap();
}

fn canonical(p: &Path) -> PathBuf {
    std::fs::canonicalize(p).unwrap()
}

fn lodash(r: &Path, version: &str, integrity: &str) {
    let dir = format!("node_modules/.pnpm/lodash@{version}/node_modules/lodash");
    write(
        r,
        &format!("{dir}/package.json"),
        &format!(r#"{{"name":"lodash","version":"{version}","main":"index.js"}}"#),
    );
    write(r, &format!("{dir}/index.js"), "module.exports = 1;\n");
    symlink(
        r,
        &format!("../../../node_modules/.pnpm/lodash@{version}/node_modules/lodash"),
        "packages/a/node_modules/lodash",
    );
    write(
        r,
        "pnpm-lock.yaml",
        &format!(
            "lockfileVersion: '9.0'\nimporters:\n  .: {{}}\n  packages/a:\n    dependencies:\n      lodash:\n        specifier: ^4\n        version: {version}\npackages:\n  lodash@{version}:\n    resolution: {{integrity: {integrity}}}\nsnapshots:\n  lodash@{version}: {{}}\n"
        ),
    );
}

fn fixture(r: &Path) {
    write(r, ".gitignore", "node_modules\n.turbotrace\n");
    write(
        r,
        "package.json",
        r#"{"name":"root","private":true,"workspaces":["packages/*"],"scripts":{"gen":"node gen.js"}}"#,
    );
    write(r, "gen.js", "console.log(1);\n");
    write(
        r,
        "turbo.json",
        r#"{"tasks":{"//#gen":{"outputs":["tools/**/*.gen.ts"]},"build":{"dependsOn":["^build"]}}}"#,
    );
    write(
        r,
        "tools/b.js",
        "const fs = require('fs');\nconst path = require('path');\nmodule.exports = \
         fs.readdirSync(path.join(__dirname, 'fixtures'));\nrequire('./x.gen');\n",
    );
    write(r, "tools/fixtures/g.json", "{}\n");
    write(r, "src/root.ts", "import a from 'a';\nexport default a;\n");
    write(
        r,
        "packages/a/package.json",
        r#"{"name":"a","main":"src/index.ts","scripts":{"build":"tsc -p ."}}"#,
    );
    write(
        r,
        "packages/a/src/index.ts",
        "import { u } from './util';\nimport b from 'b';\nimport _ from 'lodash';\nimport \
         './missing';\nconst loc = require('./locales/' + lang + '.json');\nexport const x = u;\n",
    );
    write(r, "packages/a/src/util.ts", "export const u = 1;\n");
    write(r, "packages/a/src/locales/en.json", "{}");
    write(
        r,
        "packages/b/package.json",
        r#"{"name":"b","main":"src/index.ts","scripts":{"build":"tsc -p ."}}"#,
    );
    write(r, "packages/b/src/index.ts", "export default 2;\n");
    write(r, "docs/guide.md", "# guide\n");
    lodash(r, "4.17.21", "sha512-old");
    symlink(r, "../packages/a", "node_modules/a");
    symlink(r, "../../../packages/b", "packages/a/node_modules/b");
}

fn opts(root: &Path, out: &Path) -> GraphOptions {
    GraphOptions {
        root: root.to_path_buf(),
        members: crate::support::members(root),
        out: Some(out.to_path_buf()),
        externals: Externals::Stop,
        threads: 2,
        ..Default::default()
    }
}

fn export(out: &Path) -> (String, Vec<String>) {
    let g = Graph::open(out).unwrap();
    let mut buf = Vec::new();
    turborepo_trace_graph::json::write_json(&g, Some(g.root()), true, &mut buf).unwrap();
    let keys = g
        .manifest()
        .shards
        .iter()
        .map(|s| format!("{} {} {}", s.kind, s.root, s.key))
        .collect();
    (String::from_utf8(buf).unwrap(), keys)
}

fn store_bytes(out: &Path) -> Vec<u8> {
    let t = tempfile::tempdir().unwrap();
    let file = t.path().join("store.tta");
    artifact::pack(
        out,
        &file,
        &PackOptions {
            label: Some("same".into()),
            ..Default::default()
        },
    )
    .unwrap();
    std::fs::read(file).unwrap()
}

fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        if e.file_name() == ".turbotrace" {
            continue;
        }
        let t = to.join(e.file_name());
        let ty = e.file_type().unwrap();
        if ty.is_symlink() {
            turborepo_trace_core::os::symlink(std::fs::read_link(e.path()).unwrap(), &t).unwrap();
        } else if ty.is_dir() {
            copy_tree(&e.path(), &t);
        } else {
            std::fs::copy(e.path(), &t).unwrap();
        }
    }
}

fn expect<'a>(root: &'a Path, out: &'a Path) -> impl Fn(&Header) -> Result<String, String> + 'a {
    move |_| {
        turborepo_trace_store::build::options_digest_of(&opts(root, out), &langs())
            .map_err(|e| e.to_string())
    }
}

fn unpack(file: &Path, root: &Path, out: &Path) -> Result<artifact::UnpackReport, ArtifactError> {
    artifact::unpack(file, out, root, &expect(root, out), &[], false)
}

struct Packed {
    _t: tempfile::TempDir,
    root: PathBuf,
    scratch: PathBuf,
}

impl Packed {
    fn new(make: impl FnOnce(&Path)) -> Packed {
        let t = tempfile::tempdir().unwrap();
        let base = canonical(t.path());
        let root = base.join("first/checkout");
        std::fs::create_dir_all(&root).unwrap();
        make(&root);
        build(&opts(&root, &root.join(".turbotrace")), &langs()).unwrap();
        let scratch = base.join("scratch");
        std::fs::create_dir_all(&scratch).unwrap();
        Packed {
            _t: t,
            root,
            scratch,
        }
    }

    fn pack(&self, name: &str, caches: bool) -> PathBuf {
        let file = self.scratch.join(name);
        artifact::pack(
            &self.root.join(".turbotrace"),
            &file,
            &PackOptions {
                label: Some("0123abcd".into()),
                caches,
                ..Default::default()
            },
        )
        .unwrap();
        file
    }

    fn elsewhere(&self, name: &str) -> PathBuf {
        let to = self.scratch.join(name).join("deeper/other-checkout");
        copy_tree(&self.root, &to);
        to
    }
}

fn refreshed_equals_cold(root: &Path, what: &str) -> turborepo_trace_store::BuildReport {
    let out = root.join(".turbotrace");
    let mut r = build(&opts(root, &out), &langs()).unwrap();
    let fresh = tempfile::tempdir().unwrap();
    build(&opts(root, fresh.path()), &langs()).unwrap();
    let (got_json, got_keys) = export(&out);
    let (fresh_json, fresh_keys) = export(fresh.path());
    if got_json != fresh_json {
        let got: std::collections::BTreeSet<&str> = got_json.lines().collect();
        let fr: std::collections::BTreeSet<&str> = fresh_json.lines().collect();
        let mut diff: Vec<String> = got
            .difference(&fr)
            .take(6)
            .map(|l| format!("only restored: {}", l.trim()))
            .collect();
        diff.extend(
            fr.difference(&got)
                .take(6)
                .map(|l| format!("only fresh: {}", l.trim())),
        );
        panic!(
            "{what}: the restored graph differs from a fresh build:\n{}",
            diff.join("\n")
        );
    }
    assert_eq!(got_keys, fresh_keys, "{what}: shard keys");
    assert!(
        store_bytes(&out) == store_bytes(fresh.path()),
        "{what}: the stores differ in bytes under equal keys"
    );
    r.wait_for_writes();
    r
}

#[test]
fn a_graph_restored_at_another_location_is_reused_whole() {
    let p = Packed::new(fixture);
    let file = p.pack("graph.tta", false);
    let h = artifact::read_header(&file).unwrap();
    assert_eq!(h.label.as_deref(), Some("0123abcd"));
    assert_eq!(h.build_id, turborepo_trace_store::build::build_id());
    assert!(!h.has_caches());
    assert_eq!(
        h.sections
            .iter()
            .map(|s| s.name.as_str())
            .collect::<Vec<_>>(),
        ["graph.json", "files", "pack"]
    );

    let there = p.elsewhere("b");
    let out = there.join(".turbotrace");
    let r = unpack(&file, &there, &out).unwrap();
    assert_eq!(r.header, h);
    assert!(!out.join("cache").exists());
    assert!(!out.join("store/pack.log").exists());
    let m = turborepo_trace_store::Manifest::read(&out).unwrap();
    assert_eq!(Path::new(&m.root), there);

    let r = refreshed_equals_cold(&there, "same tree, another location");
    assert_eq!((r.traced, r.written), (0, 0), "every shard is reused");
    assert_eq!(r.analyzed_files, 0);
    assert!(r.reused > 2);
}

#[test]
fn installing_a_graph_leaves_unrelated_staging_files_alone() {
    let p = Packed::new(fixture);
    let file = p.pack("graph.tta", false);
    let there = p.elsewhere("staging");
    let out = there.join(".turbotrace");
    let staging = out
        .join("store")
        .join(format!("pack.tmp.{}", std::process::id()));
    std::fs::create_dir_all(out.join("store")).unwrap();
    std::fs::write(&staging, "unrelated").unwrap();
    unpack(&file, &there, &out).unwrap();
    assert_eq!(std::fs::read_to_string(staging).unwrap(), "unrelated");
}

#[cfg(unix)]
#[test]
fn a_linked_cache_directory_installs_nothing_and_removes_nothing() {
    let p = Packed::new(fixture);
    let file = p.pack("graph.tta", false);
    let there = p.elsewhere("linked-cache");
    let out = there.join(".turbotrace");
    let outside = p.scratch.join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    for name in ["composed", "tables"] {
        std::fs::write(outside.join(name), "kept").unwrap();
    }
    std::fs::create_dir_all(&out).unwrap();
    turborepo_trace_core::os::symlink(&outside, out.join("cache")).unwrap();

    let r = unpack(&file, &there, &out);
    assert!(
        matches!(&r, Err(ArtifactError::Linked(at)) if *at == out.join("cache")),
        "{:?}",
        r.map(|u| u.header.label)
    );
    for name in ["composed", "tables"] {
        assert_eq!(std::fs::read_to_string(outside.join(name)).unwrap(), "kept");
    }
    assert!(turborepo_trace_store::Manifest::read(&out).is_none());

    std::fs::remove_file(out.join("cache")).unwrap();
    unpack(&file, &there, &out).unwrap();
}

#[test]
fn an_edit_after_the_artifact_retraces_its_package_only() {
    let p = Packed::new(fixture);
    let file = p.pack("graph.tta", false);
    let there = p.elsewhere("b");
    write(&there, "packages/b/src/index.ts", "export default 3;\n");
    write(&there, "packages/b/src/more.ts", "import './index';\n");
    unpack(&file, &there, &there.join(".turbotrace")).unwrap();
    let r = refreshed_equals_cold(&there, "one package edited");
    assert_eq!(r.traced, 1, "only packages/b");
    assert_eq!(r.analyzed_files, 2);
}

#[test]
fn the_artifact_is_a_function_of_the_tree() {
    let p = Packed::new(fixture);
    let first = std::fs::read(p.pack("one.tta", false)).unwrap();
    let first_caches = std::fs::read(p.pack("one-caches.tta", true)).unwrap();
    build(&opts(&p.root, &p.root.join(".turbotrace")), &langs()).unwrap();
    assert_eq!(first, std::fs::read(p.pack("again.tta", false)).unwrap());

    let there = p.elsewhere("c");
    let out = there.join(".turbotrace");
    build(
        &GraphOptions {
            threads: 5,
            ..opts(&there, &out)
        },
        &langs(),
    )
    .unwrap();
    for (caches, expected) in [(false, &first), (true, &first_caches)] {
        let file = p.scratch.join("two.tta");
        artifact::pack(
            &out,
            &file,
            &PackOptions {
                label: Some("0123abcd".into()),
                caches,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(
            *expected == std::fs::read(&file).unwrap(),
            "same tree, same artifact bytes (caches: {caches})"
        );
    }
}

#[test]
fn what_is_checked_against_its_graph_travels_when_it_is_there() {
    let p = Packed::new(fixture);
    let plain = std::fs::read(p.pack("plain.tta", false)).unwrap();
    let name = artifact::CHECKED[0];
    assert_eq!(name, "cache/xfile-trace");
    let kept = p.root.join(".turbotrace").join(name);
    std::fs::create_dir_all(kept.parent().unwrap()).unwrap();
    std::fs::write(&kept, b"a recorded run").unwrap();
    let file = p.pack("graph.tta", false);
    let h = artifact::read_header(&file).unwrap();
    assert!(!h.has_caches());
    assert_eq!(
        h.sections
            .iter()
            .map(|s| s.name.as_str())
            .collect::<Vec<_>>(),
        ["graph.json", "files", "pack", name]
    );
    let there = p.elsewhere("b");
    write(&there, "packages/b/src/index.ts", "export default 3;\n");
    let out = there.join(".turbotrace");
    unpack(&file, &there, &out).unwrap();
    assert_eq!(std::fs::read(out.join(name)).unwrap(), b"a recorded run");
    assert!(!out.join("cache/composed").exists());
    std::fs::remove_file(out.join(name)).unwrap();
    refreshed_equals_cold(&there, "restored with a recorded run, then edited");
    std::fs::write(out.join(name), b"another run").unwrap();
    let plain_file = p.scratch.join("plain.tta");
    artifact::unpack(&plain_file, &out, &there, &expect(&there, &out), &[], true).unwrap();
    assert_eq!(std::fs::read(out.join(name)).unwrap(), b"another run");
    std::fs::write(&kept, b"").unwrap();
    assert!(plain == std::fs::read(p.pack("empty.tta", false)).unwrap());
    let mut bytes = std::fs::read(&file).unwrap();
    let n = bytes.len();
    bytes[n - 1] ^= 0x55;
    let bad = p.scratch.join("bad.tta");
    std::fs::write(&bad, &bytes).unwrap();
    let again = p.elsewhere("c");
    assert!(unpack(&bad, &again, &again.join(".turbotrace")).is_err());
    assert!(!again.join(".turbotrace").join(name).exists());
    assert!(turborepo_trace_store::Manifest::read(&again.join(".turbotrace")).is_none());
}

#[test]
fn packed_caches_answer_the_first_open() {
    let p = Packed::new(fixture);
    let file = p.pack("graph.tta", true);
    let h = artifact::read_header(&file).unwrap();
    assert!(h.has_caches());
    let there = p.elsewhere("b");
    let out = there.join(".turbotrace");
    unpack(&file, &there, &out).unwrap();
    let r = refreshed_equals_cold(&there, "restored with caches");
    assert_eq!(r.traced, 0);
    let again = p.elsewhere("d");
    let out = again.join(".turbotrace");
    unpack(&file, &again, &out).unwrap();
    build(&opts(&again, &out), &langs()).unwrap();
    let g = Graph::open(&out).unwrap();
    assert_eq!(g.load_stats().link_us, 0, "composed parts were not rebuilt");
    let edited = p.elsewhere("e");
    write(
        &edited,
        "packages/a/src/util.ts",
        "import './other';\nexport const u = 2;\n",
    );
    write(&edited, "packages/a/src/other.ts", "export {};\n");
    unpack(&file, &edited, &edited.join(".turbotrace")).unwrap();
    refreshed_equals_cold(&edited, "restored with caches, then edited");
}

fn with_header(bytes: &[u8], edit: impl FnOnce(&mut serde_json::Value)) -> Vec<u8> {
    let n = u32::from_le_bytes(bytes[8..12].try_into().unwrap()) as usize;
    let mut h: serde_json::Value = serde_json::from_slice(&bytes[12..12 + n]).unwrap();
    edit(&mut h);
    let head = serde_json::to_vec(&h).unwrap();
    let mut out = bytes[..8].to_vec();
    out.extend_from_slice(&(head.len() as u32).to_le_bytes());
    out.extend_from_slice(&head);
    out.extend_from_slice(&xxhash_rust::xxh3::xxh3_64(&head).to_le_bytes());
    out.extend_from_slice(&bytes[12 + n + 8..]);
    out
}

#[test]
fn an_artifact_that_does_not_fit_installs_nothing() {
    let p = Packed::new(fixture);
    let good = std::fs::read(p.pack("graph.tta", true)).unwrap();
    let there = p.elsewhere("b");
    let out = there.join(".turbotrace");
    let file = p.scratch.join("bad.tta");
    let try_bytes = |bytes: &[u8]| {
        std::fs::write(&file, bytes).unwrap();
        let r = unpack(&file, &there, &out);
        assert!(turborepo_trace_store::Manifest::read(&out).is_none());
        assert!(!out.join("store/pack").exists());
        assert!(!out.join("cache/composed").exists());
        r.unwrap_err()
    };

    assert!(matches!(try_bytes(b""), ArtifactError::NotAnArtifact(_)));
    assert!(matches!(
        try_bytes(b"not an artifact at all"),
        ArtifactError::NotAnArtifact(_)
    ));
    assert!(matches!(try_bytes(&good[..40]), ArtifactError::Corrupt(_)));
    assert!(matches!(
        try_bytes(&good[..good.len() - 1]),
        ArtifactError::Corrupt(_)
    ));
    let mut longer = good.clone();
    longer.push(0);
    assert!(matches!(try_bytes(&longer), ArtifactError::Corrupt(_)));
    let n = u32::from_le_bytes(good[8..12].try_into().unwrap()) as usize;
    let mut bad = good.clone();
    bad[12 + n / 2] ^= 1;
    assert!(matches!(try_bytes(&bad), ArtifactError::Corrupt(_)));
    let mut bad = good.clone();
    bad[12 + n + 8 + 20] ^= 0x10;
    let e = try_bytes(&bad);
    assert!(matches!(e, ArtifactError::Corrupt(_)), "{e}");
    let e = try_bytes(&with_header(&good, |h| h["build_id"] = "0000".into()));
    assert!(matches!(e, ArtifactError::Incompatible(_)), "{e}");
    let e = try_bytes(&with_header(&good, |h| h["format"] = 1.into()));
    assert!(matches!(e, ArtifactError::Incompatible(_)), "{e}");
    let e = try_bytes(&with_header(&good, |h| h["version"] = 99.into()));
    assert!(matches!(e, ArtifactError::NotAnArtifact(_)), "{e}");
    let e = try_bytes(&with_header(&good, |h| {
        h["options_digest"] = "00000000000000000000000000000000".into()
    }));
    assert!(matches!(e, ArtifactError::Incompatible(_)), "{e}");
    let e = try_bytes(&with_header(&good, |h| {
        h["sections"][2]["raw"] = 7.into();
    }));
    assert!(matches!(e, ArtifactError::Corrupt(_)), "{e}");
    std::fs::write(&file, &good).unwrap();
    assert!(
        matches!(
            artifact::unpack(
                &file,
                &out,
                &there,
                &|_| Err("no languages".into()),
                &[],
                false
            ),
            Err(ArtifactError::Incompatible(_))
        ),
        "a digest that cannot be computed rejects"
    );
    assert!(turborepo_trace_store::Manifest::read(&out).is_none());

    let r = refreshed_equals_cold(&there, "after rejected artifacts");
    assert!(r.traced > 0 && r.analyzed_files > 0);
}

fn place(bytes: &[u8], h: &Header, at: usize) -> String {
    let n = u32::from_le_bytes(bytes[8..12].try_into().unwrap()) as usize;
    if at < 8 {
        return format!("magic, byte {at}");
    }
    if at < 12 {
        return format!("header length, byte {}", at - 8);
    }
    if at < 12 + n {
        return format!("header, byte {} of {n}", at - 12);
    }
    if at < 12 + n + 8 {
        return format!("header checksum, byte {}", at - 12 - n);
    }
    let mut pos = 12 + n + 8;
    for s in &h.sections {
        for (i, c) in s.chunks.iter().enumerate() {
            let end = pos + c.zst as usize;
            if at < end {
                return format!(
                    "{}, chunk {i} (a frame of {} bytes), byte {}",
                    s.name,
                    c.zst,
                    at - pos
                );
            }
            pos = end;
        }
    }
    format!("after the last chunk, byte {}", at - pos)
}

fn installs(file: &Path, root: &Path, out: &Path, digest: &str) -> bool {
    let ok = artifact::unpack(file, out, root, &|_| Ok(digest.to_owned()), &[], false).is_ok();
    let left = turborepo_trace_store::Manifest::read(out).is_some()
        || ["store/pack", "cache/composed", "cache/tables"]
            .iter()
            .chain(artifact::CHECKED)
            .any(|f| out.join(f).exists());
    if ok || left {
        let _ = std::fs::remove_dir_all(out);
    }
    ok || left
}

const WORKFLOW_NAMING_THE_ROOT: &str =
    "name: ci\non: push\njobs:\n  test:\n    runs-on: ubuntu-latest\n    steps:\n      - uses: \
     actions/checkout@v4\n      - run: cat ${{ github.workspace }}/docs/guide.md\n      - run: \
     REPORT=\"${{ github.workspace }}/report.json\" node gen.js\n";

#[test]
fn no_damaged_byte_installs_anything() {
    for located in [false, true] {
        let p = Packed::new(|r| {
            fixture(r);
            if located {
                write(r, ".github/workflows/ci.yml", WORKFLOW_NAMING_THE_ROOT);
            }
        });
        let run: Vec<u8> = (0..600u32)
            .flat_map(|i| (i * i % 251).to_le_bytes())
            .collect();
        let kept = p.root.join(".turbotrace").join(artifact::CHECKED[0]);
        std::fs::create_dir_all(kept.parent().unwrap()).unwrap();
        std::fs::write(&kept, &run).unwrap();
        let path = p.pack("graph.tta", true);
        let bytes = std::fs::read(&path).unwrap();
        let h = artifact::read_header(&path).unwrap();
        assert_eq!(h.located.is_some(), located);
        assert_eq!(h.sections.last().unwrap().name, artifact::CHECKED[0]);
        let there = p.elsewhere("b");
        let out = there.join(".turbotrace");
        let digest = expect(&there, &out)(&h).unwrap();
        let installs = |file: &Path| installs(file, &there, &out, &digest);
        assert!(
            installs(&path),
            "the artifact as it was packed is installed"
        );

        let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        let put = |at: usize, byte: u8| {
            use turborepo_trace_core::os::FileExt;
            file.write_all_at(&[byte], at as u64).unwrap();
        };
        let n = u32::from_le_bytes(bytes[8..12].try_into().unwrap()) as usize;
        let mut ends = vec![12 + n + 8];
        let mut sections = Vec::new();
        for s in &h.sections {
            sections.push((s.name.as_str(), *ends.last().unwrap()));
            for c in &s.chunks {
                ends.push(ends.last().unwrap() + c.zst as usize);
            }
        }
        assert_eq!(*ends.last().unwrap(), bytes.len());
        let start_of = |name: &str| sections.iter().find(|s| s.0 == name).map(|s| s.1);
        let from = match located {
            false => 0,
            true => start_of("cache/composed").expect("packed with the caches"),
        };
        let mut accepted = Vec::new();
        for at in from..bytes.len() {
            let every = at < 12 || ends.iter().any(|e| (*e..e + 8).contains(&at));
            let mut bits = 0u8;
            for bit in 0..8 {
                if !every && bit != at % 8 {
                    continue;
                }
                put(at, bytes[at] ^ (1 << bit));
                if installs(&path) {
                    bits |= 1 << bit;
                }
            }
            put(at, bytes[at]);
            if bits != 0 {
                accepted.push(format!(
                    "file byte {at}, bits {bits:#010b} flipped one at a time: {}",
                    place(&bytes, &h, at)
                ));
            }
        }
        let cut = p.scratch.join("cut.tta");
        for end in ends {
            for len in [end - 1, end, end + 1] {
                if len >= bytes.len() {
                    continue;
                }
                std::fs::write(&cut, &bytes[..len]).unwrap();
                if installs(&cut) {
                    accepted.push(format!(
                        "cut off after {len} of {} bytes: before {}",
                        bytes.len(),
                        place(&bytes, &h, len)
                    ));
                }
            }
        }
        assert!(
            accepted.is_empty(),
            "{} damaged artifact(s) of {} bytes were installed (located: {located}; sections: \
             {}):\n{}",
            accepted.len(),
            bytes.len(),
            h.sections
                .iter()
                .map(|s| format!("{} {} chunk(s)", s.name, s.chunks.len()))
                .collect::<Vec<_>>()
                .join(", "),
            accepted.join("\n")
        );
    }
}

#[test]
fn an_existing_graph_is_kept_unless_forced() {
    let p = Packed::new(fixture);
    let file = p.pack("graph.tta", false);
    let there = p.elsewhere("b");
    let out = there.join(".turbotrace");
    write(&there, "packages/b/src/index.ts", "export default 4;\n");
    build(&opts(&there, &out), &langs()).unwrap();
    let before = std::fs::read(out.join("graph.json")).unwrap();
    assert!(matches!(
        unpack(&file, &there, &out),
        Err(ArtifactError::Exists(_))
    ));
    assert_eq!(before, std::fs::read(out.join("graph.json")).unwrap());
    artifact::unpack(&file, &out, &there, &expect(&there, &out), &[], true).unwrap();
    assert_ne!(before, std::fs::read(out.join("graph.json")).unwrap());
    let r = refreshed_equals_cold(&there, "forced over an existing graph");
    assert_eq!(r.traced, 1);
}

#[test]
fn extra_files_travel_by_name_only_when_asked_for() {
    let p = Packed::new(fixture);
    let dir = p.root.join(".turbotrace");
    std::fs::write(dir.join("lang-args.json"), "{\"tags\":[\"x\"]}").unwrap();
    let file = p.scratch.join("graph.tta");
    artifact::pack(
        &dir,
        &file,
        &PackOptions {
            extra: vec!["lang-args.json".into(), "absent.json".into()],
            ..Default::default()
        },
    )
    .unwrap();
    let h = artifact::read_header(&file).unwrap();
    assert_eq!(h.extra.len(), 1);
    assert_eq!(h.label, None);
    let there = p.elsewhere("b");
    let out = there.join(".turbotrace");
    artifact::unpack(
        &file,
        &out,
        &there,
        &expect(&there, &out),
        &["lang-args.json"],
        false,
    )
    .unwrap();
    assert_eq!(
        std::fs::read_to_string(out.join("lang-args.json")).unwrap(),
        "{\"tags\":[\"x\"]}"
    );
    let other = p.elsewhere("c");
    let out = other.join(".turbotrace");
    unpack(&file, &other, &out).unwrap();
    assert!(!out.join("lang-args.json").exists());
}

#[test]
fn the_digest_computed_without_a_build_is_the_builds() {
    let t = tempfile::tempdir().unwrap();
    let r = canonical(t.path());
    fixture(&r);
    for (i, o) in [
        opts(&r, &r.join("g0")),
        GraphOptions {
            conditions: vec!["development".into()],
            include_types: false,
            ..opts(&r, &r.join("g1"))
        },
        GraphOptions {
            target: Some("linux/arm64".into()),
            externals: Externals::Follow,
            max_glob: 17,
            ..opts(&r, &r.join("g2"))
        },
    ]
    .into_iter()
    .enumerate()
    {
        let built = build(&o, &langs()).unwrap().manifest.options_digest;
        let computed = turborepo_trace_store::build::options_digest_of(&o, &langs()).unwrap();
        assert_eq!(built, computed, "options {i}");
    }
}

#[test]
fn a_marker_or_scope_directory_that_appears_retraces_its_walk_ups() {
    let t = tempfile::tempdir().unwrap();
    let base = canonical(t.path());
    let r = base.join("repo");
    write(&r, ".gitignore", "node_modules\n.turbotrace\n");
    write(
        &r,
        "package.json",
        r#"{"name":"root","private":true,"workspaces":["packages/*"]}"#,
    );
    write(&r, "packages/a/package.json", r#"{"name":"a"}"#);
    write(
        &r,
        "packages/a/src/t.ts",
        "/// <reference types=\"@types/absent\" />\nimport s from '@scope/missing';\nexport \
         default s;\n",
    );
    write(&r, "packages/b/package.json", r#"{"name":"b"}"#);
    write(
        &r,
        "packages/b/index.ts",
        "import m from 'missing-pkg';\nexport default m;\n",
    );
    symlink(&r, "../../b", "packages/a/node_modules/b");
    let out = r.join(".turbotrace");
    build(&opts(&r, &out), &langs()).unwrap();
    let file = base.join("before.tta");
    artifact::pack(&out, &file, &PackOptions::default()).unwrap();

    for scope in ["@types", "@scope"] {
        write(
            &r,
            &format!("packages/a/node_modules/{scope}/other/package.json"),
            &format!(r#"{{"name":"{scope}/other","version":"1.0.0"}}"#),
        );
    }
    let report = refreshed_equals_cold(&r, "scope directories appeared");
    assert_eq!(report.traced, 1, "packages/a");
    write(
        &r,
        "packages/b/node_modules/zzz/package.json",
        r#"{"name":"zzz","version":"1.0.0"}"#,
    );
    let report = refreshed_equals_cold(&r, "a node_modules directory appeared");
    assert_eq!(report.traced, 1, "packages/b");
    std::fs::remove_dir_all(&out).unwrap();
    unpack(&file, &r, &out).unwrap();
    let report = refreshed_equals_cold(&r, "restored from before the directories appeared");
    assert_eq!(report.traced, 2);
    std::fs::remove_dir_all(r.join("packages/a/node_modules/@types")).unwrap();
    std::fs::remove_dir_all(r.join("packages/b/node_modules")).unwrap();
    refreshed_equals_cold(&r, "the directories are gone again");
}

#[test]
fn a_shard_that_names_its_checkout_is_traced_again_elsewhere() {
    let p = Packed::new(|r| {
        fixture(r);
        write(r, ".github/workflows/ci.yml", WORKFLOW_NAMING_THE_ROOT);
    });
    let file = p.pack("graph.tta", true);
    let h = artifact::read_header(&file).unwrap();
    let located = h
        .located
        .as_ref()
        .expect("the workflow's shard names the root");
    assert_eq!(located.shards.len(), 1, "the root package's shard");

    let same = p.scratch.join("g-same");
    let r = artifact::unpack(&file, &same, &p.root, &expect(&p.root, &same), &[], false).unwrap();
    assert_eq!(r.relocated, 0);
    assert!(same.join("cache/composed").exists());
    let r = build(&opts(&p.root, &same), &langs()).unwrap();
    assert_eq!((r.traced, r.written), (0, 0));

    let there = p.elsewhere("b");
    let out = there.join(".turbotrace");
    let r = unpack(&file, &there, &out).unwrap();
    assert_eq!(r.relocated, 1);
    assert!(!out.join("cache/composed").exists());
    let r = refreshed_equals_cold(&there, "a shard that names its checkout");
    assert_eq!((r.traced, r.written), (1, 1));
    let again = there.join("../again.tta");
    artifact::pack(&out, &again, &PackOptions::default()).unwrap();
    let h2 = artifact::read_header(&again).unwrap();
    let l2 = h2.located.expect("located here too");
    assert_eq!(l2.shards, located.shards, "the same key");
    assert_ne!(l2.root, located.root);
}

fn jest_tests(out: &Path) -> Vec<String> {
    use turborepo_trace_graph::GraphView;
    let g = Graph::open(out).unwrap();
    g.tests(Some("jest"))
        .into_iter()
        .map(|n| g.path(n).to_owned())
        .collect()
}

#[test]
fn a_pattern_that_the_place_decides_is_evaluated_where_the_graph_is_restored() {
    let p = Packed::new(|r| {
        write(r, ".gitignore", "node_modules\n.turbotrace\n");
        write(r, "package.json", r#"{"name":"root","version":"1.0.0"}"#);
        write(
            r,
            "jest.config.js",
            "module.exports = { testMatch: ['**/src/**/*.test.js'] };\n",
        );
        write(r, "lib.js", "module.exports = 1;\n");
        write(
            r,
            "src/a.test.js",
            "require('../lib');\ntest('a', () => {});\n",
        );
        write(
            r,
            "tools/x.test.js",
            "require('../lib');\ntest('x', () => {});\n",
        );
    });
    assert!(!p.root.iter().any(|c| c == "src"), "{}", p.root.display());
    assert_eq!(jest_tests(&p.root.join(".turbotrace")), ["src/a.test.js"]);
    let file = p.pack("graph.tta", true);
    let h = artifact::read_header(&file).unwrap();
    assert!(h.located.is_none(), "an ordinary place is in no shard");

    let same = p.elsewhere("ordinary");
    let u = unpack(&file, &same, &same.join(".turbotrace")).unwrap();
    assert_eq!(u.relocated, 0);
    let r = refreshed_equals_cold(&same, "a pattern at another ordinary place");
    assert_eq!((r.traced, r.written), (0, 0));

    let there = p.scratch.join("named/src/checkout");
    copy_tree(&p.root, &there);
    let out = there.join(".turbotrace");
    unpack(&file, &there, &out).unwrap();
    let r = refreshed_equals_cold(&there, "a pattern that names the place");
    assert_eq!((r.traced, r.written), (1, 1));
    assert_eq!(jest_tests(&out), ["src/a.test.js", "tools/x.test.js"]);

    let again = p.scratch.join("named.tta");
    artifact::pack(&out, &again, &PackOptions::default()).unwrap();
    let h = artifact::read_header(&again).unwrap();
    assert_eq!(
        h.located.as_ref().map(|l| l.shards.len()),
        Some(1),
        "the shard of the place that decides"
    );
    let back = p.elsewhere("back");
    let u = unpack(&again, &back, &back.join(".turbotrace")).unwrap();
    assert_eq!(u.relocated, 1);
    let r = refreshed_equals_cold(&back, "back at an ordinary place");
    assert_eq!((r.traced, r.written), (1, 1));
    assert_eq!(jest_tests(&back.join(".turbotrace")), ["src/a.test.js"]);

    let other = p.scratch.join("other/src/deeper/checkout");
    copy_tree(&p.root, &other);
    let u = unpack(&again, &other, &other.join(".turbotrace")).unwrap();
    assert_eq!(u.relocated, 1);
    let r = refreshed_equals_cold(&other, "another place that decides");
    assert_eq!((r.traced, r.written), (1, 1));
    assert_eq!(
        jest_tests(&other.join(".turbotrace")),
        ["src/a.test.js", "tools/x.test.js"]
    );
}

#[test]
fn task_fixtures_restore_like_a_cold_build() {
    let dir =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../turborepo-trace-testkit/fixtures/tasks");
    let mut names: Vec<String> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap())
        .filter(|e| e.file_type().unwrap().is_dir())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    assert!(names.len() > 10);
    for name in names {
        let p = Packed::new(|root| {
            copy_tree(&dir.join(&name), root);
            write(root, ".gitignore", "node_modules\n.turbotrace\n");
        });
        let file = p.pack("graph.tta", true);
        let there = p.elsewhere("b");
        let u = unpack(&file, &there, &there.join(".turbotrace")).unwrap();
        let r = refreshed_equals_cold(&there, &name);
        assert_eq!(
            (r.traced, r.written),
            (u.relocated, u.relocated),
            "{name}: shards traced again"
        );
    }
}

#[derive(Clone, Debug)]
enum Edit {
    Write(usize, Vec<usize>),
    Delete(usize),
    BumpLodash(u8),
    AddPackage,
    Tsconfig(bool),
    Uninstall,
    Script(bool),
    Scope(bool),
}

const FILES: &[&str] = &[
    "packages/a/src/index.ts",
    "packages/a/src/util.ts",
    "packages/a/src/missing.ts",
    "packages/a/src/dir/index.ts",
    "packages/a/src/locales/de.json",
    "packages/b/src/index.ts",
    "packages/b/src/other.ts",
    "src/root.ts",
    "packages/c/src/c.ts",
    "tools/x.gen.ts",
    "tools/fixtures/h.json",
];

const LINES: &[&str] = &[
    "import { u } from './util';",
    "import './missing';",
    "import _ from 'lodash';",
    "import b from 'b';",
    "import d from './dir';",
    "const l = require('./locales/' + x + '.json');",
    "import o from '../../b/src/other';",
    "import a from 'a';",
    "import p from '@/util';",
    "import type { T } from './types';",
    "const w = require(name);",
    "/// <reference types=\"@types/absent\" />",
    "import s from '@types/missing';",
];

fn edit() -> impl Strategy<Value = Edit> {
    prop_oneof![
        4 => (0..FILES.len(), proptest::collection::vec(0..LINES.len(), 0..4))
            .prop_map(|(f, l)| Edit::Write(f, l)),
        2 => (0..FILES.len()).prop_map(Edit::Delete),
        1 => (0u8..3).prop_map(Edit::BumpLodash),
        1 => Just(Edit::AddPackage),
        1 => any::<bool>().prop_map(Edit::Tsconfig),
        1 => Just(Edit::Uninstall),
        1 => any::<bool>().prop_map(Edit::Script),
        2 => any::<bool>().prop_map(Edit::Scope),
    ]
}

fn apply(r: &Path, e: &Edit) {
    match e {
        Edit::Write(f, lines) => {
            let mut s: String = lines.iter().map(|&l| format!("{}\n", LINES[l])).collect();
            s.push_str("export default 1;\n");
            write(r, FILES[*f], &s);
        }
        Edit::Delete(f) => {
            let _ = std::fs::remove_file(r.join(FILES[*f]));
        }
        Edit::BumpLodash(v) => lodash(r, &format!("4.17.{}", 30 + v), &format!("sha512-{v}")),
        Edit::AddPackage => write(r, "packages/c/package.json", r#"{"name":"c"}"#),
        Edit::Uninstall => {
            let _ = std::fs::remove_file(r.join("packages/a/node_modules/lodash"));
        }
        Edit::Tsconfig(on) => {
            if *on {
                write(
                    r,
                    "packages/a/tsconfig.json",
                    r#"{"compilerOptions":{"baseUrl":".","paths":{"@/*":["src/*"]}}}"#,
                );
            } else {
                let _ = std::fs::remove_file(r.join("packages/a/tsconfig.json"));
            }
        }
        Edit::Scope(on) => {
            let dir = r.join("packages/a/node_modules/@types");
            if *on {
                write(
                    r,
                    "packages/a/node_modules/@types/other/package.json",
                    r#"{"name":"@types/other","version":"1.0.0"}"#,
                );
            } else {
                let _ = std::fs::remove_dir_all(dir);
            }
        }
        Edit::Script(on) => write(
            r,
            "packages/b/package.json",
            if *on {
                r#"{"name":"b","main":"src/index.ts","scripts":{"build":"tsc -p .","lint":"eslint src"}}"#
            } else {
                r#"{"name":"b","main":"src/index.ts"}"#
            },
        ),
    }
}

#[cfg(unix)]
fn created_file_mode(dir: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    let p = dir.join("umask-probe");
    std::fs::write(&p, b"x").unwrap();
    let mode = std::fs::metadata(&p).unwrap().permissions().mode() & 0o777;
    std::fs::remove_file(&p).unwrap();
    mode
}

#[cfg(unix)]
#[test]
fn a_packed_artifact_and_its_graph_follow_the_process_umask() {
    use std::os::unix::fs::PermissionsExt;
    let p = Packed::new(fixture);
    let file = p.pack("graph.tta", false);
    let expect = created_file_mode(&p.scratch);
    let packed = std::fs::metadata(&file).unwrap().permissions().mode() & 0o777;
    assert_eq!(packed, expect, "artifact pack");
    let there = p.elsewhere("modes");
    let out = there.join(".turbotrace");
    unpack(&file, &there, &out).unwrap();
    for rel in ["graph.json", "store/pack"] {
        let got = std::fs::metadata(out.join(rel))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(got, expect, "{rel}");
    }
}

#[test]
fn gc_removes_an_interrupted_store_write_and_leaves_checkout_files() {
    let p = Packed::new(fixture);
    let out = p.root.join(".turbotrace");
    let store = out.join("store");
    let orphan = store.join("pack.tmp.4242.1");
    let notes = store.join("checkout-notes");
    let foreign = store.join(".tmpAbC123");
    std::fs::write(&orphan, b"partial").unwrap();
    std::fs::write(&notes, b"keep").unwrap();
    std::fs::write(&foreign, b"not ours").unwrap();
    turborepo_trace_store::gc(&out).unwrap();
    assert!(
        !orphan.exists(),
        "an interrupted store write is a store file"
    );
    assert_eq!(std::fs::read(&notes).unwrap(), b"keep");
    assert_eq!(std::fs::read(&foreign).unwrap(), b"not ours");
}

fn check_restored_then_refreshed_equals_fresh(before: &[Edit], after: &[Edit], caches: bool) {
    let p = Packed::new(fixture);
    let file = p.pack("graph.tta", caches);
    let there = p.elsewhere("b");
    for e in before {
        apply(&there, e);
    }
    unpack(&file, &there, &there.join(".turbotrace")).unwrap();
    refreshed_equals_cold(&there, &format!("restored after {before:?}"));
    for e in after {
        apply(&there, e);
        refreshed_equals_cold(&there, &format!("restored after {before:?}, then {e:?}"));
    }
}

proptest! {
    #![proptest_config(proptest_config(DEFAULT_CASES))]

    #[test]
    fn restored_then_refreshed_equals_fresh(
        before in proptest::collection::vec(edit(), 0..5),
        after in proptest::collection::vec(edit(), 0..3),
        caches in any::<bool>(),
    ) {
        check_restored_then_refreshed_equals_fresh(&before, &after, caches);
    }
}

proptest! {
    #![proptest_config(proptest_config(EXTENDED_CASES))]

    #[test]
    #[ignore = "extended trace-store sweep"]
    fn restored_then_refreshed_equals_fresh_extended(
        before in proptest::collection::vec(edit(), 0..5),
        after in proptest::collection::vec(edit(), 0..3),
        caches in any::<bool>(),
    ) {
        check_restored_then_refreshed_equals_fresh(&before, &after, caches);
    }
}
