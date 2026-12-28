use std::{
    collections::{BTreeSet, HashMap},
    path::{Path, PathBuf},
};

use rayon::prelude::*;
use xxhash_rust::xxh3::Xxh3;

use crate::{
    build::{
        Cx, LOCK_LINK, ObsAcc, PendingFile, PendingKey, PendingRef, SEEN_LINK, link_digest,
        lock_link_digest, seen_digest,
    },
    hash::{join, split},
    normalize::{ABOVE, DIR_ABSENT, Normalized, PRESENCE, nearest_dir_on, probe_dir},
    paths::abs,
    shard::{
        ArchivedFileRec, ArchivedShard, ArchivedTargetRec, FRAMEWORK_LEVEL, FileRec, LinkRec,
        MembershipRec, ProbeRec, ProbeStateRec, StatesRec, TargetRec, UncRec,
    },
    workspace::PackageDef,
};

pub(crate) struct States {
    probes: Vec<u64>,
    memberships: Vec<u64>,
    configs: Vec<u64>,
    found: Vec<u64>,
    links: Vec<u64>,
    fw: u128,
}

impl States {
    pub(crate) fn rec(self) -> StatesRec {
        StatesRec {
            probes: self
                .probes
                .iter()
                .enumerate()
                .filter(|(_, s)| **s != 0)
                .map(|(i, s)| ProbeStateRec {
                    probe: i as u32,
                    state: *s,
                })
                .collect(),
            memberships: self.memberships,
            configs: self.configs,
            found: self.found,
            links: self.links,
            fw: split(self.fw),
        }
    }
}

fn digest(parts: &[&str]) -> u64 {
    let mut h = Xxh3::new();
    for p in parts {
        h.update(&(p.len() as u64).to_le_bytes());
        h.update(p.as_bytes());
    }
    h.digest()
}

pub(crate) fn states(cx: &Cx, s: &ArchivedShard) -> States {
    let fs = cx.tracer.fs();
    let root = cx.pkg_root_abs(s.package.root.as_str());
    let walkups_ok = crate::normalize::walkups_ok(s.package.root.as_str(), s.probes.as_slice());
    let probes: Vec<u64> = s
        .probes
        .as_slice()
        .par_chunks(512)
        .flat_map_iter(|chunk| {
            let mut paths = Vec::new();
            let mut last_dir: Option<(&str, Option<u64>)> = None;
            chunk
                .iter()
                .map(|p| {
                    let mut h: Option<Xxh3> = None;
                    for (tag, expand) in PRESENCE {
                        paths.clear();
                        if !walkups_ok {
                            continue;
                        }
                        expand(p, &mut paths);
                        for rel in &paths {
                            let a = abs(&root, rel);
                            if tag == ABOVE && !a.starts_with(&cx.repo) {
                                continue;
                            }
                            if let Some(kind) = crate::normalize::presence(fs, &a) {
                                let h = h.get_or_insert_with(Xxh3::new);
                                h.update(tag.as_bytes());
                                h.update(&(rel.len() as u64).to_le_bytes());
                                h.update(rel.as_bytes());
                                h.update(kind.as_bytes());
                            }
                        }
                    }
                    if h.is_none()
                        && let Some(dir) = probe_dir(p)
                    {
                        if !matches!(&last_dir, Some((d, _)) if *d == dir) {
                            let there = fs.dir_exact(&abs(&root, dir));
                            let nearest = (!there).then(|| nearest_dir_on(fs, &root, dir));
                            let absent = nearest.map(|n| digest(&[DIR_ABSENT, n.as_str()]).max(1));
                            last_dir = Some((dir, absent));
                        }
                        if let Some((_, Some(absent))) = last_dir {
                            return absent;
                        }
                    }
                    h.map_or(0, |h| h.digest().max(1))
                })
                .collect::<Vec<u64>>()
        })
        .collect();
    let memberships: Vec<u64> = s
        .memberships
        .as_slice()
        .par_iter()
        .enumerate()
        .map(|(i, m)| {
            if s.hub_members.binary_search(&(i as u32).into()).is_ok() {
                return 0;
            }
            cx.membership_digest(&abs(&root, m.dir.as_str()), m.pattern.as_str())
                .0 as u64
        })
        .collect();
    let path_only = |i: usize| s.path_configs.binary_search(&(i as u32).into()).is_ok();
    let view = |c: &str| crate::normalize::view_config(c).map(|p| abs(&root, p));
    let content: Vec<PathBuf> = s
        .configs
        .iter()
        .enumerate()
        .filter(|(i, c)| !path_only(*i) && view(c.as_str()).is_none())
        .map(|(_, c)| abs(&root, c.as_str()))
        .collect();
    let mut hashes = cx.hashes.hash_many(&content).into_iter();
    let configs: Vec<u64> = s
        .configs
        .iter()
        .enumerate()
        .map(|(i, c)| {
            if let Some(p) = view(c.as_str()) {
                return match crate::build::view_digest(cx, c.as_str(), &p) {
                    Some(x) => (x as u64) ^ ((x >> 64) as u64),
                    None => digest(&["missing"]),
                };
            }
            if path_only(i) {
                let p = abs(&root, c.as_str());
                let is_file = match cx.is_file_memo.get(&p) {
                    Some(v) => *v,
                    None => {
                        let v = fs.is_file(&p);
                        cx.is_file_memo.insert(p, v);
                        v
                    }
                };
                return digest(&["path", if is_file { "file" } else { "missing" }]);
            }
            match hashes.next().flatten() {
                Some(x) => (x as u64) ^ ((x >> 64) as u64),
                None => digest(&["missing"]),
            }
        })
        .collect();
    let found: Vec<u64> = s
        .obs
        .found
        .as_slice()
        .par_iter()
        .map(|f| {
            let d = crate::build::found_digest(cx, &abs(&root, f.as_str()));
            (d as u64) ^ ((d >> 64) as u64)
        })
        .collect();
    let links: Vec<u64> = s
        .obs
        .links
        .iter()
        .map(|l| {
            let d = if let Some(rest) = l.location.strip_prefix(LOCK_LINK) {
                lock_link_digest(cx, rest)
            } else if let Some(rest) = l.location.strip_prefix(SEEN_LINK) {
                seen_digest(cx, &abs(&root, rest))
            } else {
                link_digest(cx, &abs(&root, l.location.as_str()))
            };
            (d as u64) ^ ((d >> 64) as u64)
        })
        .collect();
    States {
        probes,
        memberships,
        configs,
        found,
        links,
        fw: {
            let d = cx.fw_configs.digest_for(s.package.root.as_str());
            match crate::fw::place_state(cx, s) {
                Some(below) => {
                    let mut h = Xxh3::new();
                    h.update(crate::fw::place_word(below).as_bytes());
                    h.update(&d.to_le_bytes());
                    h.digest128()
                }
                None => d,
            }
        },
    }
}

pub(crate) struct Plan {
    pub keep: Vec<Option<u32>>,
    pub kept: usize,
}

fn disabled() -> bool {
    static OFF: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *OFF.get_or_init(|| turborepo_trace_core::debug::var_os("NO_FILE_REUSE").is_some())
}

fn debug() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| turborepo_trace_core::debug::var_os("DEBUG_REUSE").is_some())
}

fn pseudo(f: &ArchivedFileRec) -> bool {
    crate::tasks::is_pseudo_lang(f.lang.as_ref().map(|l| l.as_str()))
}

fn gone(
    cx: &Cx,
    old: &ArchivedShard,
    entry: &HashMap<&str, usize>,
    found: &[bool],
    links: &[bool],
    configs: &[bool],
) -> Option<String> {
    let fs = cx.tracer.fs();
    let root = cx.pkg_root_abs(old.package.root.as_str());
    if let Some(f) = old
        .files
        .iter()
        .find(|f| !pseudo(f) && !entry.contains_key(f.path.as_str()))
    {
        return Some(format!("the package's file {}", f.path.as_str()));
    }
    if let Some(f) = old
        .obs
        .found
        .iter()
        .zip(found)
        .find(|(f, changed)| **changed && !fs.is_file(&abs(&root, f.as_str())))
    {
        return Some(format!("the reached file {}", f.0.as_str()));
    }
    let link_gone = |l: &crate::shard::ArchivedLinkRec| {
        let location = l.location.as_str();
        if let Some(rest) = location.strip_prefix(LOCK_LINK) {
            let (importer, name) = rest.split_once(':').unwrap_or((rest, ""));
            cx.ids.lock_resolve(importer, name).is_none()
        } else if let Some(rest) = location.strip_prefix(SEEN_LINK) {
            l.name.is_empty()
                || crate::build::seen_state(cx, &abs(&root, rest))
                    .package
                    .is_none()
        } else {
            !fs.is_dir(&abs(&root, location))
        }
    };
    if let Some(l) = old
        .obs
        .links
        .iter()
        .zip(links)
        .find(|(l, changed)| **changed && link_gone(l))
    {
        return Some(format!("the place of the link {}", l.0.location.as_str()));
    }
    if let Some(c) = old.configs.iter().zip(configs).find(|(c, changed)| {
        **changed && !fs.is_file(&abs(&root, crate::normalize::config_path(c.as_str())))
    }) {
        return Some(format!("the config {}", c.0.as_str()));
    }
    None
}

pub(crate) fn plan(
    cx: &Cx,
    def: &PackageDef,
    rels: &[String],
    hashes: Option<&[Option<u128>]>,
    old: &ArchivedShard,
) -> Option<Plan> {
    if disabled() || old.package.name.as_str() != def.name {
        return None;
    }
    let hashes = hashes?;
    let then = &old.obs.states;
    let now = states(cx, old);
    let why = |what: &str| {
        if debug() {
            turborepo_stdio::stderrln!("reuse {:?}: nothing kept: {what}", def.root);
        }
    };
    if then.memberships.len() != now.memberships.len()
        || then.configs.len() != now.configs.len()
        || then.found.len() != now.found.len()
        || then.links.len() != now.links.len()
    {
        why("the previous shard has no observation states");
        return None;
    }
    if join([then.fw[0].to_native(), then.fw[1].to_native()]) != now.fw {
        why(
            "the framework config files that can govern the package changed, or the checkout \
             moved across a node_modules directory",
        );
        return None;
    }
    if old
        .located
        .iter()
        .any(|l| *cx.places.state(l.spec.as_str()) != *l.root.as_str())
    {
        why("the place of the checkout decides which files are tests");
        return None;
    }
    let mut probe_then = vec![0u64; now.probes.len()];
    for e in then.probes.iter() {
        *probe_then.get_mut(e.probe.to_native() as usize)? = e.state.to_native();
    }
    let differs = |a: &[u64], b: &[rkyv::Archived<u64>]| -> Vec<bool> {
        a.iter().zip(b).map(|(x, y)| *x != y.to_native()).collect()
    };
    let probes: Vec<bool> = now
        .probes
        .iter()
        .zip(&probe_then)
        .map(|(x, y)| x != y)
        .collect();
    let memberships = differs(&now.memberships, &then.memberships);
    let configs = differs(&now.configs, &then.configs);
    let found = differs(&now.found, &then.found);
    let links = differs(&now.links, &then.links);
    let any = |ix: &rkyv::vec::ArchivedVec<rkyv::Archived<u32>>, changed: &[bool]| {
        ix.iter().any(|i| changed[i.to_native() as usize])
    };
    let path_only = |i: u32| old.path_configs.binary_search(&i.into()).is_ok();
    let key_changed: Vec<bool> = old
        .key_groups
        .iter()
        .map(|g| {
            any(&g.probes, &probes)
                || any(&g.memberships, &memberships)
                || any(&g.configs, &configs)
                || any(&g.links, &links)
        })
        .collect();
    let entry: HashMap<&str, usize> = rels
        .iter()
        .enumerate()
        .map(|(i, r)| (r.as_str(), i))
        .collect();

    if let Some(what) = gone(cx, old, &entry, &found, &links, &configs) {
        why(&format!("{what}: what was there is gone"));
        return None;
    }

    let shared = old.files.as_slice().par_iter().find_map_any(|f| {
        if pseudo(f) {
            return None;
        }
        let config = |c: &rkyv::Archived<u32>| old.configs[c.to_native() as usize].as_str();
        if let Some(c) = f
            .key_configs
            .iter()
            .find(|c| configs[c.to_native() as usize])
        {
            return Some(format!(
                "key-only config {} of {}",
                config(c),
                f.path.as_str()
            ));
        }
        for r in f.refs.iter() {
            if r.index.to_native() != FRAMEWORK_LEVEL {
                continue;
            }
            if let Some(m) = r
                .memberships
                .iter()
                .find(|m| memberships[m.to_native() as usize])
            {
                let m = &old.memberships[m.to_native() as usize];
                return Some(format!(
                    "listing {} :: {} of the framework group of {}",
                    m.dir.as_str(),
                    m.pattern.as_str(),
                    f.path.as_str()
                ));
            }
            if let Some(c) = r
                .configs
                .iter()
                .find(|c| configs[c.to_native() as usize] && config(c) != f.path.as_str())
            {
                return Some(format!(
                    "config {} of the framework group of {}",
                    config(c),
                    f.path.as_str()
                ));
            }
        }
        None
    });
    if let Some(what) = shared {
        why(&format!("shared framework state changed ({what})"));
        return None;
    }

    let keep_one = |f: &ArchivedFileRec| -> Result<usize, &'static str> {
        if pseudo(f) {
            return Err("pseudo-file");
        }
        if f.extraction.is_none() {
            return Err("no extraction");
        }
        let ei = *entry.get(f.path.as_str()).ok_or("no longer an entry")?;
        let same = f
            .hash
            .as_ref()
            .is_some_and(|h| hashes[ei] == Some(join([h[0].to_native(), h[1].to_native()])));
        if !same {
            return Err("contents changed");
        }
        if any(&f.found, &found) {
            return Err("a file it reached");
        }
        if any(&f.links, &links) {
            return Err("a package link");
        }
        if any(&f.key_groups, &key_changed) {
            return Err("a key observation");
        }
        for r in f.refs.iter() {
            if any(&r.probes, &probes) {
                return Err("a path it looked for");
            }
            if any(&r.memberships, &memberships) {
                return Err("a listing");
            }
            if any(&r.configs, &configs) {
                return Err("a config it read");
            }
            if r.configs.iter().any(|c| path_only(c.to_native())) {
                return Err("a path-only config");
            }
            for e in r.edges.iter() {
                if let ArchivedTargetRec::File(t) = &e.target {
                    let still = old
                        .files
                        .get(t.to_native() as usize)
                        .is_some_and(|t| !pseudo(t) && entry.contains_key(t.path.as_str()));
                    if !still {
                        return Err("a file of the package it reached");
                    }
                }
            }
        }
        Ok(ei)
    };
    let verdicts: Vec<Result<usize, &'static str>> =
        old.files.as_slice().par_iter().map(keep_one).collect();
    let kept: Vec<(usize, u32)> = verdicts
        .iter()
        .enumerate()
        .filter_map(|(fi, v)| v.ok().map(|ei| (ei, fi as u32)))
        .collect();
    if debug() {
        let mut reasons: std::collections::BTreeMap<&str, usize> = Default::default();
        for v in &verdicts {
            if let Err(r) = v {
                *reasons.entry(r).or_default() += 1;
            }
        }
        let count = |c: &[bool]| c.iter().filter(|x| **x).count();
        turborepo_stdio::stderrln!(
            "reuse {:?}: {} of {} entries kept; changed: {} probes, {} listings, {} configs, {} \
             reached files, {} links; traced again: {:?}",
            def.root,
            kept.len(),
            rels.len(),
            count(&probes),
            count(&memberships),
            count(&configs),
            count(&found),
            count(&links),
            reasons
        );
    }
    if kept.is_empty() {
        return None;
    }
    let mut keep = vec![None; rels.len()];
    for (ei, fi) in &kept {
        keep[*ei] = Some(*fi);
    }
    Some(Plan {
        keep,
        kept: kept.len(),
    })
}

#[allow(clippy::expect_used)]
pub(crate) fn pending(old: &ArchivedShard, fi: u32, file_ix: &HashMap<&str, u32>) -> PendingFile {
    let mut rec: FileRec =
        rkyv::deserialize::<FileRec, rkyv::rancor::Error>(&old.files[fi as usize])
            .expect("validated shard");
    let own = |a: &crate::shard::ArchivedProbeRec| -> ProbeRec {
        rkyv::deserialize::<ProbeRec, rkyv::rancor::Error>(a).expect("validated shard")
    };
    let refs = std::mem::take(&mut rec.refs)
        .into_iter()
        .map(|mut r| {
            for e in &mut r.edges {
                if let TargetRec::File(t) = &mut e.target {
                    *t = file_ix[old.files[*t as usize].path.as_str()];
                }
            }
            let norm = Normalized::from_records(
                r.probes
                    .iter()
                    .map(|&i| own(&old.probes[i as usize]))
                    .collect(),
                r.memberships
                    .iter()
                    .map(|&i| {
                        let m = &old.memberships[i as usize];
                        MembershipRec {
                            dir: m.dir.to_string(),
                            pattern: m.pattern.to_string(),
                        }
                    })
                    .collect(),
                r.configs
                    .iter()
                    .map(|&i| old.configs[i as usize].to_string())
                    .collect(),
            );
            r.probes = Vec::new();
            r.memberships = Vec::new();
            r.configs = Vec::new();
            PendingRef {
                rec: r,
                norm,
                pins: Vec::new(),
            }
        })
        .collect();
    let uncs = std::mem::take(&mut rec.uncertainties)
        .into_iter()
        .map(|u| {
            (
                UncRec {
                    kind: u.kind,
                    line: u.line,
                    span: u.span,
                    detail: old.details[u.detail as usize].to_string(),
                    origin: u.origin,
                    assumption: u.assumption,
                },
                u.scope,
                u.effect,
            )
        })
        .collect();
    let found: BTreeSet<String> = rec
        .found
        .iter()
        .map(|&i| old.obs.found[i as usize].to_string())
        .collect();
    let links: BTreeSet<LinkRec> = rec
        .links
        .iter()
        .map(|&i| {
            rkyv::deserialize::<LinkRec, rkyv::rancor::Error>(&old.obs.links[i as usize])
                .expect("validated shard")
        })
        .collect();
    let keys = std::mem::take(&mut rec.key_groups)
        .into_iter()
        .map(PendingKey::Kept)
        .collect();
    rec.key_configs = Vec::new();
    rec.found = Vec::new();
    rec.links = Vec::new();
    PendingFile {
        rec,
        refs,
        keys,
        uncs,
        acc: ObsAcc {
            found,
            links,
            ..Default::default()
        },
    }
}

#[allow(clippy::expect_used)]
pub(crate) fn key_set(old: &ArchivedShard, i: u32) -> crate::build::KeyRecords {
    let g = &old.key_groups[i as usize];
    let norm = Normalized::from_records(
        g.probes
            .iter()
            .map(|i| {
                rkyv::deserialize::<ProbeRec, rkyv::rancor::Error>(
                    &old.probes[i.to_native() as usize],
                )
                .expect("validated shard")
            })
            .collect(),
        g.memberships
            .iter()
            .map(|i| {
                let m = &old.memberships[i.to_native() as usize];
                MembershipRec {
                    dir: m.dir.to_string(),
                    pattern: m.pattern.to_string(),
                }
            })
            .collect(),
        g.configs
            .iter()
            .map(|i| old.configs[i.to_native() as usize].to_string())
            .collect(),
    );
    let links = g
        .links
        .iter()
        .map(|i| {
            rkyv::deserialize::<LinkRec, rkyv::rancor::Error>(
                &old.obs.links[i.to_native() as usize],
            )
            .expect("validated shard")
        })
        .collect();
    (norm, links, g.framework)
}

#[allow(clippy::type_complexity)]
pub(crate) fn kept_framework(
    cx: &Cx,
    old: &ArchivedShard,
    fi: u32,
    root_abs: &Path,
    rel: String,
) -> (
    Vec<(String, &'static str, Vec<PathBuf>)>,
    Vec<PathBuf>,
    Vec<crate::fw::Reached>,
) {
    let tests = old.tests.as_slice();
    let lo = tests.partition_point(|t| t.file.to_native() < fi);
    let marks = tests[lo..]
        .iter()
        .take_while(|t| t.file.to_native() == fi)
        .filter_map(|t| {
            let (id, _) = crate::fw::GRAPH_FRAMEWORKS
                .iter()
                .find(|(id, _)| *id == t.framework.as_str())?;
            let cwds = t
                .cwds
                .iter()
                .map(|c| {
                    if c.is_empty() {
                        cx.repo.clone()
                    } else {
                        cx.repo.join(c.as_str())
                    }
                })
                .collect();
            Some((rel.clone(), *id, cwds))
        })
        .collect();
    let keys = old.files[fi as usize]
        .key_configs
        .iter()
        .map(|i| abs(root_abs, old.configs[i.to_native() as usize].as_str()))
        .collect();
    (marks, keys, Vec::new())
}
