use std::path::PathBuf;

use turborepo_trace_core::{Edge, LangTraits, RefFlags, RefKind, Target};

use crate::{
    build::TargetCx,
    paths::rel_to,
    shard::{CrossRec, LinkRec},
};

pub(crate) fn read_flags<'p>(
    lang: Option<&str>,
    kind: RefKind,
    mut targets: impl Iterator<Item = &'p std::path::Path>,
) -> RefFlags {
    let exts: &[&str] = lang.map_or(&[], |l| LangTraits::of(l).source_extensions);
    if exts.is_empty() {
        return RefFlags::empty();
    }
    let data = match kind {
        RefKind::FsRead | RefKind::FsReadDir | RefKind::Asset => true,
        RefKind::Embed => !targets.any(|p| {
            p.extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| exts.contains(&e))
        }),
        _ => false,
    };
    if data {
        RefFlags::DATA
    } else {
        RefFlags::empty()
    }
}

pub(crate) fn link(tcx: &TargetCx<'_>, edge: &Edge) -> Option<(LinkRec, CrossRec, Vec<PathBuf>)> {
    let Target::External(name) = &edge.to else {
        return None;
    };
    if tcx.follow {
        return None;
    }
    let cx = tcx.cx;
    let li = cx.ids.external(name, cx.tracer.fs())?;
    let link = LinkRec {
        location: rel_to(tcx.root_abs, &cx.repo, &li.root),
        name: li.id.name.clone(),
        version: li.id.version.clone(),
        integrity: li.id.integrity.clone(),
        root: rel_to(&cx.repo, &cx.repo, &li.root),
    };
    let module = name.rsplit_once('@').map_or(&**name, |(m, _)| m);
    let subpath = edge
        .spec
        .strip_prefix(module)
        .map(|s| s.trim_start_matches('/').to_owned())
        .unwrap_or_default();
    let cross = CrossRec {
        name: li.id.name,
        version: Some(li.id.version),
        subpath,
    };
    Some((link, cross, li.pins))
}
