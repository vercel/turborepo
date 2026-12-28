use std::path::Path;

use super::cache;
use crate::{
    manifest::Manifest,
    shard::{self, LoadedShard, Shard},
};

const STAMP: &str = crate::cache_file::COMPOSED_FOR;
const MAX_CHANGED: usize = 64;
const MAX_CHANGED_BYTES: usize = 48 << 20;

fn cache_key(path: &Path) -> Option<u128> {
    use std::io::Read;
    let mut head = [0u8; 24];
    std::fs::File::open(path).ok()?.read_exact(&mut head).ok()?;
    Some(u128::from_le_bytes(head[8..24].try_into().ok()?))
}

pub(super) fn stamp(cache: &Path, manifest: &Manifest) {
    if let Ok(bytes) = serde_json::to_vec(manifest) {
        let _ = crate::write_atomic(&cache.join(STAMP), &bytes);
    }
}

fn for_composition(mut s: Shard) -> Shard {
    s.key.clear();
    s.obs.states = Default::default();
    for f in &mut s.files {
        f.hash = None;
        f.extraction = None;
        for r in &mut f.refs {
            r.line = 0;
            for e in &mut r.edges {
                e.span = [0, 0];
            }
        }
        for u in &mut f.uncertainties {
            u.line = 0;
            u.span = [0, 0];
        }
    }
    s
}

pub(super) fn same_for_composition(a: &LoadedShard, b: &LoadedShard) -> bool {
    let (x, y) = (a.get(), b.get());
    if x.files.len() != y.files.len()
        || x.probes.len() != y.probes.len()
        || x.memberships.len() != y.memberships.len()
        || x.configs.len() != y.configs.len()
        || x.tasks.len() != y.tasks.len()
        || x.hubs.len() != y.hubs.len()
    {
        return false;
    }
    for_composition(a.to_owned()) == for_composition(b.to_owned())
}

pub(super) struct Taken {
    pub composed: cache::Composed,
    pub old: Manifest,
    pub changed: Vec<(u32, u32)>,
}

pub(super) fn across_edit(
    out: &Path,
    manifest: &Manifest,
    shards: &[LoadedShard],
    pack: Option<&shard::Pack>,
    cache: &Path,
) -> Option<Taken> {
    if turborepo_trace_core::debug::var_os("NO_COMPOSED_CACHE").is_some()
        || turborepo_trace_core::debug::var_os("NO_COMPOSE_REUSE").is_some()
    {
        return None;
    }
    if cache_key(&cache.join(crate::cache_file::COMPOSED)) == Some(cache::key(manifest)) {
        return None;
    }
    let old: Manifest = serde_json::from_slice(&std::fs::read(cache.join(STAMP)).ok()?).ok()?;
    if old.files != manifest.files
        || old.shards.len() != manifest.shards.len()
        || !old.names_are_canonical()
    {
        return None;
    }
    let mut changed = Vec::new();
    for (i, (a, b)) in old.shards.iter().zip(&manifest.shards).enumerate() {
        if (&a.kind, &a.name, &a.version, &a.root) != (&b.kind, &b.name, &b.version, &b.root) {
            return None;
        }
        if a.key != b.key {
            changed.push(i);
        }
    }
    if changed.is_empty()
        || changed.len() > MAX_CHANGED
        || changed.iter().map(|&i| shards[i].len()).sum::<usize>() > MAX_CHANGED_BYTES
    {
        return None;
    }
    let store = out.join("store");
    let mut files = Vec::new();
    for &i in &changed {
        let before = shard::load_from(&store, pack, &old.shards[i].key).ok()?;
        if !same_for_composition(&before, &shards[i]) {
            return None;
        }
        let hash = |f: &shard::ArchivedFileRec| {
            f.hash
                .as_ref()
                .map(|h| [h[0].to_native(), h[1].to_native()])
        };
        for (j, (a, b)) in before
            .get()
            .files
            .iter()
            .zip(shards[i].get().files.iter())
            .enumerate()
        {
            if hash(a).is_none() || hash(a) != hash(b) {
                files.push((i as u32, j as u32));
            }
        }
    }
    let shard_files: Vec<usize> = shards.iter().map(|s| s.get().files.len()).collect();
    let bytes = std::fs::read(cache.join(crate::cache_file::COMPOSED)).ok()?;
    let composed = cache::Composed::decode(&bytes, cache::key(&old), &shard_files)?;
    Some(Taken {
        composed,
        old,
        changed: files,
    })
}
