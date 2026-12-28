//! A graph directory inside the repository (`.turbo/trace`) is
//! checkout-controlled, and it travels through caches: a commit can add a
//! `graph.json` and store files of its choosing. Names read from them stay
//! inside the store, and archives that pass their checksum but not rkyv's
//! checks are never read: a build traces their packages again.

// Test code: helpers outside `#[test]` functions unwrap and expect as the tests do.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use turborepo_trace_core::Language;
use turborepo_trace_store::{
    Graph, GraphOptions, Manifest, build, gc,
    shard::{self, Pack},
};

fn langs() -> Vec<Arc<dyn Language>> {
    vec![Arc::new(turborepo_trace_lang_js::JsLanguage)]
}

fn write(root: &Path, rel: &str, contents: &str) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, contents).unwrap();
}

/// A two-package repository at `<tmp>/repo`, its graph directory the default
/// `<repo>/.turbo/trace`.
fn repo() -> (tempfile::TempDir, PathBuf) {
    let t = tempfile::tempdir().unwrap();
    let r =
        turborepo_trace_core::fs::normalize(&std::fs::canonicalize(t.path()).unwrap()).join("repo");
    write(&r, ".gitignore", "node_modules\n.turbo\n");
    write(&r, "package.json", r#"{"name":"root","private":true}"#);
    write(&r, "pnpm-workspace.yaml", "packages:\n  - 'packages/*'\n");
    write(
        &r,
        "packages/a/package.json",
        r#"{"name":"a","version":"1.0.0"}"#,
    );
    write(&r, "packages/a/src/a.ts", "export const a = 1;\n");
    write(
        &r,
        "packages/b/package.json",
        r#"{"name":"b","version":"1.0.0","dependencies":{"a":"workspace:*"}}"#,
    );
    write(
        &r,
        "packages/b/src/b.ts",
        "import { a } from 'a';\nexport const b = a + 1;\n",
    );
    (t, r)
}

fn opts(root: &Path) -> GraphOptions {
    GraphOptions {
        root: root.to_path_buf(),
        members: crate::support::members(root),
        threads: 2,
        ..Default::default()
    }
}

fn out(root: &Path) -> PathBuf {
    root.join(turborepo_trace_store::DEFAULT_GRAPH_PATH)
}

/// Rewrites `<out>/graph.json` as `edit` says, as a commit could.
fn tamper(out: &Path, edit: impl FnOnce(&mut serde_json::Value)) {
    let p = out.join("graph.json");
    let mut v: serde_json::Value = serde_json::from_slice(&std::fs::read(&p).unwrap()).unwrap();
    edit(&mut v);
    std::fs::write(&p, serde_json::to_vec_pretty(&v).unwrap()).unwrap();
}

fn keys(m: &Manifest) -> Vec<String> {
    let mut k: Vec<String> = m.shards.iter().map(|s| s.key.clone()).collect();
    k.sort();
    k
}

#[test]
fn a_crafted_walked_file_list_name_deletes_nothing_outside_the_store() {
    let (t, r) = repo();
    let fresh = build(&opts(&r), &langs()).unwrap();
    let out = out(&r);
    let base = turborepo_trace_core::fs::normalize(&std::fs::canonicalize(t.path()).unwrap());
    // `<tmp>/victim` seen from `<tmp>/repo/.turbo/trace/store`, and by its absolute
    // path.
    let relative = base.join("victim");
    let absolute = base.join("victim-abs");
    std::fs::write(&relative, "keep").unwrap();
    std::fs::write(&absolute, "keep").unwrap();
    for name in [
        "../../../../victim".to_owned(),
        absolute.to_string_lossy().into_owned(),
    ] {
        tamper(&out, |v| {
            v["files"] = serde_json::Value::String(name.clone())
        });
        let rejected = (Manifest::read(&out).is_none(), Graph::open(&out).is_err());
        let again = build(&opts(&r), &langs()).unwrap();
        assert!(relative.exists() && absolute.exists(), "{name}: deleted");
        assert_eq!(rejected, (true, true), "{name}: not a graph");
        // The refresh writes a graph of its own, with the same shards.
        let m = Manifest::read(&out).unwrap();
        assert!(m.names_are_canonical());
        assert_eq!(keys(&m), keys(&fresh.manifest));
        assert_eq!(keys(&again.manifest), keys(&fresh.manifest));
    }
}

#[test]
fn a_crafted_shard_key_reaches_nothing_outside_the_store() {
    let (t, r) = repo();
    let fresh = build(&opts(&r), &langs()).unwrap();
    let out = out(&r);
    let store = out.join("store");
    let base = turborepo_trace_core::fs::normalize(&std::fs::canonicalize(t.path()).unwrap());
    // A file outside the store that is a valid shard: `gc` and compaction delete
    // the loose files of the shards they keep.
    let real = &fresh.manifest.shards[0].key;
    let bytes = Pack::open(&store).unwrap().get(real).unwrap().file_bytes();
    let victim = base.join("victim-shard");
    std::fs::write(&victim, &bytes).unwrap();
    let absolute = victim.to_string_lossy().into_owned();
    for key in ["../../../../victim-shard", absolute.as_str()] {
        tamper(&out, |v| {
            v["shards"][0]["key"] = serde_json::Value::String(key.to_owned());
        });
        let collected = gc(&out);
        assert!(victim.exists(), "{key}: deleted");
        assert!(collected.is_err(), "{key}");
        assert!(Manifest::read(&out).is_none(), "{key}: not a graph");
        assert!(Graph::open(&out).is_err(), "{key}");
        assert!(shard::load_from(&store, None, key).is_err(), "{key}");
        build(&opts(&r), &langs()).unwrap();
        assert!(victim.exists(), "{key}: deleted");
        assert_eq!(keys(&Manifest::read(&out).unwrap()), keys(&fresh.manifest));
    }
}

/// Shard file bytes with a valid header and checksum around an archive that is
/// not one.
fn forged(len: usize) -> Vec<u8> {
    let archive = vec![0xff; len];
    let mut out = Vec::with_capacity(32 + len);
    out.extend_from_slice(b"DTSHARD\0");
    out.extend_from_slice(&shard::FORMAT_VERSION.to_le_bytes());
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(&xxhash_rust::xxh3::xxh3_64(&archive).to_le_bytes());
    out.extend_from_slice(&[0; 8]);
    out.extend_from_slice(&archive);
    out
}

#[test]
fn forged_shards_with_valid_checksums_are_traced_again() {
    // Release builds used to check only the checksum, then read the archive
    // unchecked.
    let (_t, r) = repo();
    let fresh = build(&opts(&r), &langs()).unwrap();
    let out = out(&r);
    let store = out.join("store");
    let real = Pack::open(&store).unwrap();
    let good = real
        .get(&fresh.manifest.shards[0].key)
        .unwrap()
        .file_bytes();
    assert_eq!(&good[..8], b"DTSHARD\0", "the header this test forges");
    drop(real);
    // Every shard of the snapshot as a loose file under its own key, and a pack
    // whose log holds the same forgeries.
    for f in ["pack", "pack.log"] {
        let _ = std::fs::remove_file(store.join(f));
    }
    let records: Vec<(String, Vec<u8>)> = fresh
        .manifest
        .shards
        .iter()
        .map(|s| (s.key.clone(), forged(good.len() - 32)))
        .collect();
    for (k, b) in &records {
        std::fs::write(store.join(k), b).unwrap();
    }
    Pack::append(&store, &records, None).unwrap();
    for (k, _) in &records {
        assert!(matches!(
            shard::load_from(&store, Pack::open(&store).as_ref(), k),
            Err(shard::ShardError::Archive(..))
        ));
    }
    assert!(Graph::open(&out).is_err());
    // A build traces every package again and leaves shards that load.
    let again = build(&opts(&r), &langs()).unwrap();
    assert_eq!(keys(&again.manifest), keys(&fresh.manifest));
    let pack = Pack::open(&store);
    for s in &again.manifest.shards {
        shard::load_from(&store, pack.as_ref(), &s.key).unwrap();
    }
    Graph::open(&out).unwrap();
}

/// A commit can add `.turbo/trace`, or its store, as a link to anywhere. Now
/// that a command cleans the graph directory up, following one would delete
/// files outside the repository.
#[test]
fn a_symlinked_store_is_refused() {
    let (_t, r) = repo();
    build(&opts(&r), &langs()).unwrap();
    let out = out(&r);
    let store = out.join("store");
    let elsewhere = tempfile::tempdir().unwrap();
    let shard = "0123456789abcdef0123456789abcdef";
    std::fs::write(elsewhere.path().join(shard), "keep").unwrap();
    std::fs::remove_dir_all(&store).unwrap();
    turborepo_trace_core::os::symlink(elsewhere.path(), &store).unwrap();

    assert!(gc(&out).is_err(), "gc followed the store");
    assert!(
        turborepo_trace_store::evict(&out, None, Some(1)).is_err(),
        "eviction followed the store"
    );
    assert!(
        build(&opts(&r), &langs()).is_err(),
        "a build wrote through the store"
    );
    assert!(
        elsewhere.path().join(shard).exists(),
        "deleted outside the store"
    );
}

/// The caches below the graph directory are checkout-controlled too: eviction
/// refuses a link there, and deletes only the files a build writes.
#[test]
fn a_symlinked_cache_is_refused() {
    let (_t, r) = repo();
    build(&opts(&r), &langs()).unwrap();
    let out = out(&r);
    let cache = turborepo_trace_store::cache_dir(&out, None);
    let elsewhere = tempfile::tempdir().unwrap();
    std::fs::write(elsewhere.path().join("hashes"), "keep").unwrap();
    std::fs::remove_dir_all(&cache).unwrap();
    turborepo_trace_core::os::symlink(elsewhere.path(), &cache).unwrap();

    assert!(turborepo_trace_store::evict(&out, None, Some(1)).is_err());
    assert!(
        elsewhere.path().join("hashes").exists(),
        "deleted through the cache"
    );
}

/// `gc` deletes only what a build writes in the store: a file of the user's, a
/// directory, and a link that points outside the store all stay.
#[test]
fn gc_leaves_what_a_build_does_not_write_alone() {
    let (_t, r) = repo();
    build(&opts(&r), &langs()).unwrap();
    let out = out(&r);
    let store = out.join("store");
    let elsewhere = tempfile::tempdir().unwrap();
    let target = elsewhere.path().join("keep.txt");
    std::fs::write(&target, "keep").unwrap();
    std::fs::write(store.join("notes.txt"), "keep").unwrap();
    std::fs::create_dir(store.join("sub")).unwrap();
    turborepo_trace_core::os::symlink(&target, store.join("link")).unwrap();
    // A superseded shard version, by its name: that is the cleanup's to delete.
    let stale = "0123456789abcdef0123456789abcdef";
    std::fs::write(store.join(stale), "x").unwrap();

    let collected = gc(&out).unwrap();
    assert_eq!(collected.removed, 1, "{collected:?}");
    assert!(!store.join(stale).exists());
    assert!(store.join("notes.txt").exists(), "not a graph artifact");
    assert!(store.join("sub").is_dir(), "not a graph artifact");
    assert!(store.join("link").is_symlink(), "a link was followed");
    assert!(target.exists(), "deleted through a link");
}

/// The graph directory itself is checkout-controlled: a commit can add
/// `.turbo/trace` as a link to anywhere, and nothing there is written or
/// deleted through it.
#[test]
fn a_symlinked_graph_directory_is_refused() {
    let (_t, r) = repo();
    build(&opts(&r), &langs()).unwrap();
    let out = out(&r);
    let elsewhere = tempfile::tempdir().unwrap();
    std::fs::copy(out.join("graph.json"), elsewhere.path().join("graph.json")).unwrap();
    std::fs::remove_dir_all(&out).unwrap();
    turborepo_trace_core::os::symlink(elsewhere.path(), &out).unwrap();

    assert!(gc(&out).is_err(), "gc followed the graph directory");
    assert!(turborepo_trace_store::evict(&out, None, Some(1)).is_err());
    assert!(build(&opts(&r), &langs()).is_err());
    assert!(
        elsewhere.path().join("graph.json").exists(),
        "deleted through the graph directory"
    );
}

#[test]
fn crafted_cached_specifier_counts_are_reextracted() {
    let (_t, r) = repo();
    let fresh = build(&opts(&r), &langs()).unwrap();
    let out = out(&r);
    let store = out.join("store");

    let b_idx = fresh
        .manifest
        .shards
        .iter()
        .position(|s| s.root == "packages/b")
        .unwrap();
    let b_key = fresh.manifest.shards[b_idx].key.clone();
    for crafted in [
        vec![shard::SpecTok::Alt(u32::MAX)],
        vec![shard::SpecTok::Pattern(u32::MAX)],
    ] {
        let mut b_shard = Pack::open(&store).unwrap().get(&b_key).unwrap().to_owned();
        let b_file = b_shard
            .files
            .iter_mut()
            .find(|f| f.path == "src/b.ts")
            .unwrap();
        let ex = b_file.extraction.as_mut().unwrap();
        assert!(!ex.refs.is_empty());
        ex.refs[0].spec = crafted;
        b_shard.obs.states = shard::StatesRec::default();

        let stale_key = "00000000000000000000000000000000";
        b_shard.key = stale_key.to_owned();
        let encoded = shard::encode(&b_shard);
        for f in ["pack", "pack.log"] {
            let _ = std::fs::remove_file(store.join(f));
        }
        std::fs::write(store.join(stale_key), &encoded).unwrap();
        tamper(&out, |v| {
            v["shards"][b_idx]["key"] = serde_json::Value::String(stale_key.to_owned());
        });

        let again = build(&opts(&r), &langs()).unwrap();
        assert_eq!(again.reused_extractions, 0);
        assert_eq!(keys(&again.manifest), keys(&fresh.manifest));
    }
}

/// A shard's tables address each other by index, and neither the checksum nor
/// rkyv's structural access says whether a `u32` in it addresses an entry: a
/// commit can write one that points past the table it names. Reuse planning
/// indexes those tables directly, so one crafted index used to panic the build.
#[test]
fn crafted_cross_table_indexes_are_traced_again() {
    let (_t, r) = repo();
    let fresh = build(&opts(&r), &langs()).unwrap();
    let out = out(&r);
    let store = out.join("store");

    let b_idx = fresh
        .manifest
        .shards
        .iter()
        .position(|s| s.root == "packages/b")
        .unwrap();
    let b_key = fresh.manifest.shards[b_idx].key.clone();
    fn b_file(s: &mut shard::Shard) -> &mut shard::FileRec {
        let i = s.files.iter().position(|f| f.path == "src/b.ts").unwrap();
        &mut s.files[i]
    }
    fn a_reached_file(s: &mut shard::Shard) {
        b_file(s).found.push(u32::MAX);
    }
    fn a_key_only_config(s: &mut shard::Shard) {
        b_file(s).key_configs.push(u32::MAX);
    }
    fn a_key_observation(s: &mut shard::Shard) {
        s.key_groups.push(shard::KeyGroupRec {
            framework: false,
            probes: vec![u32::MAX],
            memberships: Vec::new(),
            configs: Vec::new(),
            links: Vec::new(),
        });
    }
    type Craft = fn(&mut shard::Shard);
    let crafters: Vec<(&str, Craft)> = vec![
        ("a reached file", a_reached_file),
        ("a key-only config", a_key_only_config),
        ("a key observation", a_key_observation),
    ];
    for (what, craft) in crafters {
        let mut b_shard = Pack::open(&store).unwrap().get(&b_key).unwrap().to_owned();
        craft(&mut b_shard);
        let stale_key = "00000000000000000000000000000000";
        b_shard.key = stale_key.to_owned();
        let encoded = shard::encode(&b_shard);
        for f in ["pack", "pack.log"] {
            let _ = std::fs::remove_file(store.join(f));
        }
        std::fs::write(store.join(stale_key), &encoded).unwrap();
        tamper(&out, |v| {
            v["shards"][b_idx]["key"] = serde_json::Value::String(stale_key.to_owned());
        });

        let again = build(&opts(&r), &langs()).unwrap();
        assert_eq!(keys(&again.manifest), keys(&fresh.manifest), "{what}");
        assert!(
            shard::decode(&encoded, "crafted").is_err(),
            "{what}: a crafted index reads as a shard"
        );
    }
}
