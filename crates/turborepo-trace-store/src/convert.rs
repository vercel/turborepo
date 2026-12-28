//! Conversions between `turborepo_trace_core` values and shard records.

use std::{borrow::Cow, collections::HashSet, path::Path, sync::Mutex};

use turborepo_trace_core::{
    Base, CachedExtraction, EdgeMark, LangId, Origin, Part, Phase, RawRef, ReadAssumption,
    RefFlags, RefKind, Span, Specifier, Tracer, Uncertainty, UncertaintyKind,
};
use turborepo_trace_graph as q;

use crate::shard::{
    ArchivedExtractionRec, ArchivedSpecTok, ArchivedUncRec, BaseRec, ExtractionRec, RawRefRec,
    SpecTok, UncRec,
};

/// Every uncertainty kind, in a fixed order (the index stored in shards).
pub const UNCERTAINTY_KINDS: [UncertaintyKind; 16] = [
    UncertaintyKind::ComputedSpecifier,
    UncertaintyKind::PartialSpecifier,
    UncertaintyKind::PatternTooBroad,
    UncertaintyKind::UnresolvedSpecifier,
    UncertaintyKind::AliasedLoader,
    UncertaintyKind::EvalLike,
    UncertaintyKind::EnvDependent,
    UncertaintyKind::CwdDependent,
    UncertaintyKind::ConditionalResolution,
    UncertaintyKind::GeneratedFile,
    UncertaintyKind::CaseMismatch,
    UncertaintyKind::ParseIncomplete,
    UncertaintyKind::UnsupportedSyntax,
    UncertaintyKind::OutsideBase,
    UncertaintyKind::UnknownCommand,
    UncertaintyKind::ShellUnsupported,
];

// Invariant: the table lists every kind (unit-tested).
#[allow(clippy::expect_used)]
fn unc_index(k: UncertaintyKind) -> u8 {
    UNCERTAINTY_KINDS
        .iter()
        .position(|x| *x == k)
        .expect("listed kind") as u8
}

// Invariant: the table lists every kind (unit-tested).
#[allow(clippy::expect_used)]
fn kind_index(k: RefKind) -> u8 {
    RefKind::ALL
        .iter()
        .position(|x| *x == k)
        .expect("listed kind") as u8
}

/// The uncertainty kind of a stored index.
pub fn query_unc_kind(i: u8) -> UncertaintyKind {
    UNCERTAINTY_KINDS
        .get(i as usize)
        .copied()
        .unwrap_or(UncertaintyKind::UnsupportedSyntax)
}

/// The packed query attribute of a core edge.
pub fn edge_attr(kind: RefKind, phase: Phase, flags: RefFlags) -> u16 {
    // Bits 0..4 are shared; core `NAMES` is not carried over and `LOCATED` has
    // its own query flag bit.
    let mut f = q::RefFlags::from_bits_truncate(flags.bits() as u8 & 0x1f);
    if flags.contains(RefFlags::LOCATED) {
        f |= q::RefFlags::LOCATED;
    }
    let mut attr = q::EdgeAttr::new(kind, phase, f);
    if flags.contains(RefFlags::CONFIG) {
        attr = attr.config();
    }
    if flags.contains(RefFlags::TEST) {
        attr = attr.test();
    }
    attr.0
}

/// Every edge mark, in a fixed order (the index stored in shards).
pub const EDGE_MARKS: [EdgeMark; 3] = EdgeMark::ALL;

/// The stored index of an edge mark.
#[allow(clippy::expect_used)]
pub fn edge_mark_index(mark: EdgeMark) -> u8 {
    EDGE_MARKS
        .iter()
        .position(|m| *m == mark)
        .expect("listed edge mark") as u8
}

/// The edge mark of a stored index.
pub fn query_edge_mark(i: u8) -> EdgeMark {
    EDGE_MARKS.get(i as usize).copied().unwrap_or_default()
}

/// Every read assumption, with `None` first (the index stored in shards).
pub const READ_ASSUMPTIONS: [Option<ReadAssumption>; 3] = [
    None,
    Some(ReadAssumption::Temp),
    Some(ReadAssumption::Mount),
];

/// The stored index of a read assumption.
#[allow(clippy::expect_used)]
pub fn assumption_index(assumption: Option<ReadAssumption>) -> u8 {
    READ_ASSUMPTIONS
        .iter()
        .position(|a| *a == assumption)
        .expect("listed read assumption") as u8
}

/// The read assumption of a stored index.
pub fn query_assumption(i: u8) -> Option<ReadAssumption> {
    READ_ASSUMPTIONS.get(i as usize).copied().flatten()
}

/// An uncertainty record with a line.
pub fn unc_rec(u: &Uncertainty, line: u32) -> UncRec {
    UncRec {
        kind: unc_index(u.kind),
        line,
        span: [u.span.start, u.span.end],
        detail: u.detail.to_string(),
        origin: origin_index(u.origin),
        assumption: assumption_index(u.assumption),
    }
}

// Invariant: the table lists every origin (unit-tested).
#[allow(clippy::expect_used)]
fn origin_index(o: turborepo_trace_core::Origin) -> u8 {
    turborepo_trace_core::Origin::ALL
        .iter()
        .position(|x| *x == o)
        .expect("listed origin") as u8
}

/// The origin of a stored index.
pub fn query_origin(i: u8) -> Origin {
    Origin::ALL.get(i as usize).copied().unwrap_or_default()
}

/// The stored effect ([`crate::shard::FileUncRec::effect`]) of a reference
/// kind.
pub fn effect_of(kind: RefKind) -> u8 {
    match q::Effect::of(kind) {
        q::Effect::None => crate::shard::EFFECT_NONE,
        q::Effect::Load => crate::shard::EFFECT_LOAD,
        q::Effect::Read => crate::shard::EFFECT_READ,
    }
}

/// The query-side effect of a stored value.
pub fn query_effect(e: u8) -> q::Effect {
    match e {
        crate::shard::EFFECT_LOAD => q::Effect::Load,
        crate::shard::EFFECT_READ => q::Effect::Read,
        _ => q::Effect::None,
    }
}

fn unc_from(r: &ArchivedUncRec) -> Uncertainty {
    let kind = UNCERTAINTY_KINDS
        .get(r.kind as usize)
        .copied()
        .unwrap_or(UncertaintyKind::UnsupportedSyntax);
    let mut u = Uncertainty::new(
        kind,
        Span::new(r.span[0].to_native(), r.span[1].to_native()),
        r.detail.as_str(),
    )
    .with_origin(
        turborepo_trace_core::Origin::ALL
            .get(r.origin as usize)
            .copied()
            .unwrap_or_default(),
    );
    if let Some(assumption) = query_assumption(r.assumption) {
        u = u.with_assumption(assumption);
    }
    u
}

/// Serializes an extraction for the cache.
pub fn extraction_rec(ex: &CachedExtraction) -> ExtractionRec {
    let refs = ex
        .refs
        .iter()
        .zip(&ex.ref_lines)
        .map(|(r, &line)| {
            let mut spec = Vec::new();
            spec_toks(&r.spec, &mut spec);
            RawRefRec {
                kind: kind_index(r.kind),
                spec,
                base: match &r.base {
                    Base::FileDir => BaseRec::FileDir,
                    Base::Cwd => BaseRec::Cwd,
                    Base::ProjectRoot => BaseRec::ProjectRoot,
                    // Resolved by the caller through `Tracer::path_of`; see `extraction_rec_in`.
                    Base::Dir(_) => BaseRec::Dir(String::new()),
                    Base::Language(s) => BaseRec::Language((*s).to_string()),
                },
                span: [r.span.start, r.span.end],
                flags: r.flags.bits(),
                phase: match r.phase {
                    Phase::Runtime => 0,
                    Phase::Build => 1,
                },
                uncertainty: r.uncertainty.as_ref().map(|u| unc_rec(u, line)),
                line,
            }
        })
        .collect();
    ExtractionRec {
        lang: ex.lang.0.to_string(),
        refs,
        diagnostics: ex
            .diagnostics
            .iter()
            .zip(&ex.diagnostic_lines)
            .map(|(d, &l)| unc_rec(d, l))
            .collect(),
        facts: ex.facts.clone(),
    }
}

/// [`extraction_rec`] with `Base::Dir` anchors written as paths.
pub fn extraction_rec_in(ex: &CachedExtraction, tracer: &Tracer) -> ExtractionRec {
    let mut rec = extraction_rec(ex);
    for (r, raw) in rec.refs.iter_mut().zip(&ex.refs) {
        if let Base::Dir(id) = raw.base {
            r.base = BaseRec::Dir(tracer.path_of(id).to_string_lossy().into_owned());
        }
    }
    rec
}

fn spec_toks(s: &Specifier<'_>, out: &mut Vec<SpecTok>) {
    match s {
        Specifier::Literal(l) => out.push(SpecTok::Literal(l.to_string())),
        Specifier::Pattern(parts) => {
            out.push(SpecTok::Pattern(parts.len() as u32));
            for p in parts {
                out.push(match p {
                    Part::Lit(l) => SpecTok::Lit(l.to_string()),
                    Part::Wild { reason } => SpecTok::Wild(reason.to_string()),
                });
            }
        }
        Specifier::Alternatives(alts) => {
            out.push(SpecTok::Alt(alts.len() as u32));
            for a in alts {
                spec_toks(a, out);
            }
        }
        Specifier::Unknown => out.push(SpecTok::Unknown),
    }
}

/// Maximum nesting depth of cached `Specifier::Alternatives`.
const MAX_SPEC_DEPTH: usize = 32;
/// Maximum cached specifier tokens in a single reference.
const MAX_SPEC_TOKENS: usize = 4096;
/// Maximum cached specifier tokens reconstructed for one file extraction.
const MAX_EXTRACTION_SPEC_TOKENS: usize = 262_144;

/// Validates that `toks` is a single complete prefix-encoded [`Specifier`]
/// within [`MAX_SPEC_TOKENS`] and [`MAX_SPEC_DEPTH`] without allocating.
fn validate_spec(toks: &[ArchivedSpecTok]) -> bool {
    if toks.is_empty() || toks.len() > MAX_SPEC_TOKENS {
        return false;
    }
    let mut stack = [0usize; MAX_SPEC_DEPTH + 1];
    stack[0] = 1;
    let mut depth = 0usize;
    let mut pos = 0usize;
    let mut promised = 1usize;

    loop {
        while stack[depth] == 0 {
            if depth == 0 {
                return pos == toks.len();
            }
            depth -= 1;
        }
        let Some(tok) = toks.get(pos) else {
            return false;
        };
        pos += 1;
        stack[depth] -= 1;
        promised -= 1;

        match tok {
            ArchivedSpecTok::Literal(_) | ArchivedSpecTok::Unknown => {}
            ArchivedSpecTok::Pattern(n) => {
                let Ok(n) = usize::try_from(n.to_native()) else {
                    return false;
                };
                let remaining = toks.len() - pos;
                if n > remaining.saturating_sub(promised) {
                    return false;
                }
                for part in &toks[pos..pos + n] {
                    if !matches!(part, ArchivedSpecTok::Lit(_) | ArchivedSpecTok::Wild(_)) {
                        return false;
                    }
                }
                pos += n;
            }
            ArchivedSpecTok::Alt(n) => {
                let Ok(n) = usize::try_from(n.to_native()) else {
                    return false;
                };
                if depth >= MAX_SPEC_DEPTH {
                    return false;
                }
                if n > 0 {
                    let remaining = toks.len() - pos;
                    let Some(next_promised) = promised.checked_add(n) else {
                        return false;
                    };
                    if next_promised > remaining {
                        return false;
                    }
                    depth += 1;
                    stack[depth] = n;
                    promised = next_promised;
                }
            }
            ArchivedSpecTok::Lit(_) | ArchivedSpecTok::Wild(_) => return false,
        }
    }
}

fn spec_from(toks: &[ArchivedSpecTok], pos: &mut usize) -> Option<Specifier<'static>> {
    let t = toks.get(*pos)?;
    *pos += 1;
    match t {
        ArchivedSpecTok::Literal(l) => Some(Specifier::Literal(Cow::Owned(l.as_str().to_owned()))),
        ArchivedSpecTok::Pattern(n) => {
            let n = usize::try_from(n.to_native()).ok()?;
            let mut parts = Vec::with_capacity(n);
            for _ in 0..n {
                match toks.get(*pos)? {
                    ArchivedSpecTok::Lit(l) => parts.push(Part::Lit(Cow::Owned(l.to_string()))),
                    ArchivedSpecTok::Wild(r) => parts.push(Part::Wild {
                        reason: Cow::Owned(r.to_string()),
                    }),
                    _ => return None,
                }
                *pos += 1;
            }
            Some(Specifier::Pattern(parts))
        }
        ArchivedSpecTok::Alt(n) => {
            let n = usize::try_from(n.to_native()).ok()?;
            let mut alts = Vec::with_capacity(n);
            for _ in 0..n {
                alts.push(spec_from(toks, pos)?);
            }
            Some(Specifier::Alternatives(alts))
        }
        ArchivedSpecTok::Unknown => Some(Specifier::Unknown),
        ArchivedSpecTok::Lit(_) | ArchivedSpecTok::Wild(_) => None,
    }
}

/// `&'static str` for language-defined base anchors, interned once per distinct
/// string.
fn static_str(s: &str) -> &'static str {
    static SET: Mutex<Option<HashSet<&'static str>>> = Mutex::new(None);
    let mut g = SET.lock().unwrap_or_else(|e| e.into_inner());
    let set = g.get_or_insert_with(HashSet::new);
    if let Some(x) = set.get(s) {
        return x;
    }
    let leaked: &'static str = Box::leak(s.to_owned().into_boxed_str());
    set.insert(leaked);
    leaked
}

/// Rebuilds a cached extraction for [`Tracer::analyze`]. `None` if the language
/// is not compiled in or the cached record is malformed.
pub fn cached_extraction(rec: &ArchivedExtractionRec, tracer: &Tracer) -> Option<CachedExtraction> {
    let lang = tracer
        .languages()
        .iter()
        .map(|l| l.id())
        .find(|l| l.0 == rec.lang.as_str())?;
    if rec.refs.len() > MAX_EXTRACTION_SPEC_TOKENS {
        return None;
    }
    let mut total_spec_tokens = 0usize;
    for r in rec.refs.iter() {
        RefKind::ALL.get(r.kind as usize)?;
        total_spec_tokens = total_spec_tokens.checked_add(r.spec.len())?;
        if total_spec_tokens > MAX_EXTRACTION_SPEC_TOKENS || !validate_spec(&r.spec) {
            return None;
        }
    }
    let mut refs = Vec::with_capacity(rec.refs.len());
    let mut ref_lines = Vec::with_capacity(rec.refs.len());
    for r in rec.refs.iter() {
        let kind = *RefKind::ALL.get(r.kind as usize)?;
        let mut pos = 0;
        let spec = spec_from(&r.spec, &mut pos)?;
        if pos != r.spec.len() {
            return None;
        }
        let base = match &r.base {
            crate::shard::ArchivedBaseRec::FileDir => Base::FileDir,
            crate::shard::ArchivedBaseRec::Cwd => Base::Cwd,
            crate::shard::ArchivedBaseRec::ProjectRoot => Base::ProjectRoot,
            crate::shard::ArchivedBaseRec::Dir(p) => {
                Base::Dir(tracer.intern(Path::new(p.as_str())))
            }
            crate::shard::ArchivedBaseRec::Language(s) => Base::Language(static_str(s.as_str())),
        };
        refs.push(RawRef {
            kind,
            spec,
            base,
            span: Span::new(r.span[0].to_native(), r.span[1].to_native()),
            flags: RefFlags::from_bits_truncate(r.flags.to_native()),
            phase: if r.phase == 1 {
                Phase::Build
            } else {
                Phase::Runtime
            },
            uncertainty: r.uncertainty.as_ref().map(unc_from),
        });
        ref_lines.push(r.line.to_native());
    }
    let diagnostics = rec.diagnostics.iter().map(unc_from).collect();
    let diagnostic_lines = rec.diagnostics.iter().map(|d| d.line.to_native()).collect();
    Some(CachedExtraction {
        lang: LangId(lang.0),
        refs,
        ref_lines,
        diagnostics,
        diagnostic_lines,
        facts: rec.facts.iter().map(|f| f.as_str().to_owned()).collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vocabularies_match_query() {
        assert_eq!(UNCERTAINTY_KINDS, UncertaintyKind::ALL);
        for (i, k) in UNCERTAINTY_KINDS.iter().enumerate() {
            assert_eq!(query_unc_kind(i as u8), *k);
            assert_eq!(query_unc_kind(i as u8).as_str(), k.as_str());
        }
        assert_eq!(query_unc_kind(u8::MAX), UncertaintyKind::UnsupportedSyntax);
        for k in RefKind::ALL {
            assert_eq!(RefKind::parse(k.as_str()), Some(k), "{k}");
        }
        for (i, o) in Origin::ALL.iter().enumerate() {
            assert_eq!(query_origin(i as u8), *o);
        }
        assert_eq!(query_origin(u8::MAX), Origin::Unknown);
        assert_eq!(EDGE_MARKS, EdgeMark::ALL);
        for (i, m) in EDGE_MARKS.iter().enumerate() {
            assert_eq!(edge_mark_index(*m), i as u8);
            assert_eq!(query_edge_mark(i as u8), *m);
        }
        assert_eq!(query_edge_mark(u8::MAX), EdgeMark::None);
        for (i, a) in READ_ASSUMPTIONS.iter().enumerate() {
            assert_eq!(assumption_index(*a), i as u8);
            assert_eq!(query_assumption(i as u8), *a);
        }
        assert_eq!(query_assumption(u8::MAX), None);
        let a = q::EdgeAttr(edge_attr(
            RefKind::Require,
            Phase::Runtime,
            RefFlags::OPTIONAL | RefFlags::TYPE_ONLY,
        ));
        assert_eq!(a.kind(), RefKind::Require);
        assert!(a.flags().contains(q::RefFlags::TYPE_ONLY));
        assert_eq!(
            a.flags().names().collect::<Vec<_>>(),
            ["optional", "type_only"]
        );
    }

    #[test]
    fn extraction_roundtrip() {
        let ex = CachedExtraction {
            lang: LangId("js"),
            refs: vec![
                RawRef::new(
                    RefKind::Import,
                    Specifier::Alternatives(vec![
                        Specifier::literal("./a"),
                        Specifier::Pattern(vec![
                            Part::Lit("./l/".into()),
                            Part::Wild { reason: "x".into() },
                        ]),
                        Specifier::Unknown,
                    ]),
                    Span::new(3, 9),
                )
                .with_flags(RefFlags::LAZY)
                .with_base(Base::Language("crate_root")),
            ],
            ref_lines: vec![2],
            diagnostics: vec![Uncertainty::new(
                UncertaintyKind::ParseIncomplete,
                Span::new(0, 1),
                "x",
            )],
            diagnostic_lines: vec![1],
            facts: vec!["env:{}".to_owned()],
        };
        let rec = extraction_rec(&ex);
        let bytes = rkyv::to_bytes::<rkyv::rancor::Failure>(&rec).unwrap();
        let archived = rkyv::access::<ArchivedExtractionRec, rkyv::rancor::Failure>(&bytes).unwrap();
        let tracer = Tracer::builder()
            .language(turborepo_trace_lang_js::JsLanguage)
            .build()
            .unwrap();
        assert_eq!(cached_extraction(archived, &tracer).unwrap(), ex);
    }

    fn extraction_with_spec(spec: Vec<SpecTok>) -> ExtractionRec {
        ExtractionRec {
            lang: "js".to_owned(),
            refs: vec![RawRefRec {
                kind: kind_index(RefKind::Import),
                spec,
                base: BaseRec::FileDir,
                span: [0, 1],
                flags: 0,
                phase: 0,
                uncertainty: None,
                line: 1,
            }],
            diagnostics: Vec::new(),
            facts: Vec::new(),
        }
    }

    #[test]
    fn rejects_malformed_specifier_tokens() {
        let tracer = Tracer::builder()
            .language(turborepo_trace_lang_js::JsLanguage)
            .build()
            .unwrap();
        let cases: &[(&str, Vec<SpecTok>)] = &[
            ("empty spec", vec![]),
            ("inflated alt count", vec![SpecTok::Alt(u32::MAX)]),
            (
                "truncated alt children",
                vec![SpecTok::Alt(2), SpecTok::Literal("./a".into())],
            ),
            (
                "nested alt starving outer sibling",
                vec![
                    SpecTok::Alt(2),
                    SpecTok::Alt(2),
                    SpecTok::Literal("./a".into()),
                    SpecTok::Literal("./b".into()),
                ],
            ),
            (
                "pattern starving outer alt sibling",
                vec![
                    SpecTok::Alt(2),
                    SpecTok::Pattern(2),
                    SpecTok::Lit("./a/".into()),
                    SpecTok::Wild("x".into()),
                ],
            ),
            ("inflated pattern count", vec![SpecTok::Pattern(u32::MAX)]),
            (
                "truncated pattern parts",
                vec![SpecTok::Pattern(2), SpecTok::Lit("./a/".into())],
            ),
            (
                "non-part token inside pattern",
                vec![SpecTok::Pattern(1), SpecTok::Literal("./a".into())],
            ),
            (
                "stray pattern lit at root",
                vec![SpecTok::Lit("./a".into())],
            ),
            (
                "stray pattern wild at root",
                vec![SpecTok::Wild("x".into())],
            ),
            (
                "trailing tokens after root spec",
                vec![SpecTok::Literal("./a".into()), SpecTok::Unknown],
            ),
        ];
        for (name, spec) in cases {
            let rec = extraction_with_spec(spec.clone());
            let bytes = rkyv::to_bytes::<rkyv::rancor::Failure>(&rec).unwrap();
            let archived =
                rkyv::access::<ArchivedExtractionRec, rkyv::rancor::Failure>(&bytes).unwrap();
            assert!(
                cached_extraction(archived, &tracer).is_none(),
                "{name}: expected invalid cache to be rejected"
            );
        }
    }

    #[test]
    fn enforces_specifier_depth_and_token_limits() {
        let tracer = Tracer::builder()
            .language(turborepo_trace_lang_js::JsLanguage)
            .build()
            .unwrap();

        let nested = |depth: usize| {
            let mut toks = vec![SpecTok::Alt(1); depth];
            toks.push(SpecTok::Unknown);
            extraction_with_spec(toks)
        };
        let at_depth = rkyv::to_bytes::<rkyv::rancor::Failure>(&nested(MAX_SPEC_DEPTH)).unwrap();
        let archived =
            rkyv::access::<ArchivedExtractionRec, rkyv::rancor::Failure>(&at_depth).unwrap();
        assert!(cached_extraction(archived, &tracer).is_some());

        let past_depth =
            rkyv::to_bytes::<rkyv::rancor::Failure>(&nested(MAX_SPEC_DEPTH + 1)).unwrap();
        let archived =
            rkyv::access::<ArchivedExtractionRec, rkyv::rancor::Failure>(&past_depth).unwrap();
        assert!(cached_extraction(archived, &tracer).is_none());

        let mut at_wide = Vec::with_capacity(MAX_SPEC_TOKENS);
        at_wide.push(SpecTok::Alt((MAX_SPEC_TOKENS - 1) as u32));
        at_wide.resize(MAX_SPEC_TOKENS, SpecTok::Unknown);
        let at_tokens =
            rkyv::to_bytes::<rkyv::rancor::Failure>(&extraction_with_spec(at_wide)).unwrap();
        let archived =
            rkyv::access::<ArchivedExtractionRec, rkyv::rancor::Failure>(&at_tokens).unwrap();
        assert!(cached_extraction(archived, &tracer).is_some());

        let mut wide = Vec::with_capacity(MAX_SPEC_TOKENS + 1);
        wide.push(SpecTok::Alt(MAX_SPEC_TOKENS as u32));
        wide.resize(MAX_SPEC_TOKENS + 1, SpecTok::Unknown);
        let past_tokens =
            rkyv::to_bytes::<rkyv::rancor::Failure>(&extraction_with_spec(wide)).unwrap();
        let archived =
            rkyv::access::<ArchivedExtractionRec, rkyv::rancor::Failure>(&past_tokens).unwrap();
        assert!(cached_extraction(archived, &tracer).is_none());

        let chunk = MAX_SPEC_TOKENS - 1;
        let ref_count = (MAX_EXTRACTION_SPEC_TOKENS / MAX_SPEC_TOKENS) + 1;
        let mut spec = Vec::with_capacity(MAX_SPEC_TOKENS);
        spec.push(SpecTok::Alt(chunk as u32));
        spec.resize(MAX_SPEC_TOKENS, SpecTok::Unknown);
        let many = ExtractionRec {
            lang: "js".to_owned(),
            refs: (0..ref_count)
                .map(|_| RawRefRec {
                    kind: kind_index(RefKind::Import),
                    spec: spec.clone(),
                    base: BaseRec::FileDir,
                    span: [0, 1],
                    flags: 0,
                    phase: 0,
                    uncertainty: None,
                    line: 1,
                })
                .collect(),
            diagnostics: Vec::new(),
            facts: Vec::new(),
        };
        let past_aggregate = rkyv::to_bytes::<rkyv::rancor::Failure>(&many).unwrap();
        let archived =
            rkyv::access::<ArchivedExtractionRec, rkyv::rancor::Failure>(&past_aggregate).unwrap();
        assert!(cached_extraction(archived, &tracer).is_none());
    }
}
