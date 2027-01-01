//! Shader modules (`.wgsl`) written with import lines.
//!
//! WGSL has no modules. Loaders add them: a JS/TS module imports a `.wgsl`
//! file, and the loader that compiles it (`@vgpu/wgsl`: a vite plugin, a
//! bundler loader) inlines the shaders that the file names in lines of ES
//! module syntax:
//!
//! ```text
//! import { hash21 } from "@vgpu/wgsl-std/hash";
//! import {
//!   Scene,
//!   project,
//! } from "./scene.wgsl";
//!
//! export fn shade(p: vec2f) -> vec3f { ... }
//! ```
//!
//! This plugin makes a `.wgsl` file a module of the graph: each import line is
//! a reference ([`RefKind::Import`]; `export … from` is a
//! [`RefKind::ReExport`]), resolved by the JS resolver like the import of a JS
//! module (a relative file as written, a package through `node_modules` or, in
//! the graph store, through the lockfile). So a changed shader reaches the
//! modules that import it through other shaders, and nothing the loader reads
//! for a module is left untraced.
//!
//! # What is read
//!
//! WGSL reserves the words `import` and `export` and has no string literals, so
//! a statement that starts with one of them belongs to a loader. Read are,
//! outside comments (`//`, nested `/* */`), at the start of a statement:
//!
//! | Statement | Reference |
//! |---|---|
//! | `import { a, b as c } from "m";` (also over several lines), `import * as n from "m";`, `import n from "m";` | `import m` |
//! | `import "m";` | `import m` |
//! | `export { a } from "m";`, `export * from "m";` | `re_export m` |
//! | `export fn …`, `export struct …`, `export const …`, `export { a };` | none: a declaration |
//!
//! The quotes may be single or double; the semicolon is optional.
//!
//! An `import` statement of any other form (`import package::util::hash;`, a
//! string that does not end on its line) is not understood, and neither is a
//! preprocessor line that includes a file (`#import …`, `#include …`): the file
//! gets a [`UncertaintyKind::ParseIncomplete`] record, which keeps the entries
//! that reach the file uncertain. An import that does not resolve keeps the
//! resolver's record, which is open in a file of this language.
//!
//! # What is assumed
//!
//! That the import lines are all a loader reads for a module, and that it
//! resolves them as a bundler resolves the import of a JS module: a relative
//! specifier names the file as written, anything else a package. A loader with
//! a module path of its own (an include directory, a registry of names) is not
//! modelled; its lines are of the forms that are recorded as not understood.

use turborepo_trace_core::{
    ExtractCx, FileId, LangId, Language, ProjectCx, RawRef, RefKind, RefSink, Resolution,
    ResolveCx, Resolver, Span, Specifier, Uncertainty, UncertaintyKind,
};

use crate::resolve::{JsResolveOptions, JsResolver};

/// Shader modules with import lines. See the module docs.
#[derive(Copy, Clone, Debug, Default)]
pub struct WgslLanguage;

impl Language for WgslLanguage {
    fn id(&self) -> LangId {
        LangId("wgsl")
    }

    fn extensions(&self) -> &'static [&'static str] {
        &["wgsl"]
    }

    fn extract<'s>(&self, src: &'s [u8], _cx: &ExtractCx<'_>, out: &mut RefSink<'s>) {
        scan(src, out);
    }

    fn resolver(&self, project: &ProjectCx<'_>) -> Box<dyn Resolver> {
        Box::new(WgslResolver {
            js: JsResolver::new(project, &JsResolveOptions::default()),
        })
    }
}

struct WgslResolver {
    js: JsResolver,
}

impl Resolver for WgslResolver {
    fn resolve(&self, r: &RawRef<'_>, from: FileId, cx: &ResolveCx<'_>) -> Resolution {
        self.js.resolve(r, from, cx)
    }

    fn clear_cache(&self) {
        self.js.clear_cache();
    }
}

fn is_ident(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b >= 0x80
}

fn comment_end(src: &[u8], i: usize) -> Option<usize> {
    match (src.get(i), src.get(i + 1)) {
        (Some(b'/'), Some(b'/')) => {
            Some(memchr::memchr(b'\n', &src[i..]).map_or(src.len(), |n| i + n))
        }
        (Some(b'/'), Some(b'*')) => {
            let mut depth = 1usize;
            let mut j = i + 2;
            while j < src.len() && depth > 0 {
                match (src[j], src.get(j + 1)) {
                    (b'/', Some(b'*')) => {
                        depth += 1;
                        j += 2;
                    }
                    (b'*', Some(b'/')) => {
                        depth -= 1;
                        j += 2;
                    }
                    _ => j += 1,
                }
            }
            Some(j)
        }
        _ => None,
    }
}

fn skip_trivia(src: &[u8], mut i: usize) -> usize {
    loop {
        match src.get(i) {
            Some(b' ' | b'\t' | b'\r' | b'\n') => i += 1,
            Some(b'/') => match comment_end(src, i) {
                Some(e) => i = e,
                None => return i,
            },
            _ => return i,
        }
    }
}

enum Stmt<'s> {
    Module(&'s str, usize),
    Plain(usize),
    Unreadable(usize),
}

fn statement(src: &[u8], after: usize, bare: bool) -> Stmt<'_> {
    let mut j = after;
    let mut last: &[u8] = b"";
    let mut any = false;
    loop {
        j = skip_trivia(src, j);
        let Some(&b) = src.get(j) else {
            return Stmt::Plain(j);
        };
        match b {
            b'"' | b'\'' => {
                if !(last == b"from" || (bare && !any)) {
                    return Stmt::Unreadable(j + 1);
                }
                let rest = &src[j + 1..];
                let Some(n) = memchr::memchr2(b, b'\n', rest) else {
                    return Stmt::Unreadable(src.len());
                };
                if rest[n] == b'\n' {
                    return Stmt::Unreadable(j + 1 + n);
                }
                return match std::str::from_utf8(&rest[..n]) {
                    Ok(s) if !s.is_empty() => Stmt::Module(s, j + 1 + n + 1),
                    _ => Stmt::Unreadable(j + 1 + n + 1),
                };
            }
            b'{' | b'}' | b',' | b'*' => {
                last = b"";
                any = true;
                j += 1;
            }
            _ if is_ident(b) => {
                let s = j;
                while j < src.len() && is_ident(src[j]) {
                    j += 1;
                }
                last = &src[s..j];
                if matches!(last, b"import" | b"export") {
                    return Stmt::Plain(s);
                }
                any = true;
            }
            _ => return Stmt::Plain(j),
        }
    }
}

/// Finds the import lines of a shader module. Linear; never panics.
pub fn scan<'s>(src: &'s [u8], out: &mut RefSink<'s>) {
    let mut i = 0;
    let mut start = true;
    while i < src.len() {
        let b = src[i];
        if let Some(e) = comment_end(src, i) {
            i = e;
            continue;
        }
        match b {
            b'\n' | b';' | b'}' => {
                start = true;
                i += 1;
            }
            b' ' | b'\t' | b'\r' => i += 1,
            b'#' if start => {
                let end = memchr::memchr(b'\n', &src[i..]).map_or(src.len(), |n| i + n);
                let word = src[i + 1..end]
                    .iter()
                    .position(|c| !is_ident(*c))
                    .map_or(end, |n| i + 1 + n);
                if matches!(&src[i + 1..word], b"import" | b"include") {
                    out.diagnostic(Uncertainty::new(
                        UncertaintyKind::ParseIncomplete,
                        Span::new(i as u32, end as u32),
                        "a preprocessor line that includes another file: what it loads is not \
                         traced",
                    ));
                }
                i = end;
            }
            _ if is_ident(b) => {
                let s = i;
                while i < src.len() && is_ident(src[i]) {
                    i += 1;
                }
                let word = &src[s..i];
                let import = word == b"import";
                if !(start && (import || word == b"export")) {
                    start = false;
                    continue;
                }
                start = false;
                if !import && !matches!(src.get(skip_trivia(src, i)), Some(b'{' | b'*')) {
                    continue;
                }
                match statement(src, i, import) {
                    Stmt::Module(spec, end) => {
                        let kind = if import {
                            RefKind::Import
                        } else {
                            RefKind::ReExport
                        };
                        out.push(RawRef::new(
                            kind,
                            Specifier::literal(spec),
                            Span::new(s as u32, end as u32),
                        ));
                        i = end;
                    }
                    Stmt::Plain(end) if !import => i = end,
                    Stmt::Plain(end) | Stmt::Unreadable(end) => {
                        let end = end.max(i);
                        out.diagnostic(Uncertainty::new(
                            UncertaintyKind::ParseIncomplete,
                            Span::new(s as u32, end as u32),
                            "an import statement that does not name its module as `from \
                             \"<module>\"`: what it loads is not traced",
                        ));
                        i = end;
                    }
                }
                start = true;
            }
            _ => {
                start = false;
                i += 1;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;

    fn refs(src: &str) -> Vec<String> {
        let mut sink = RefSink::new();
        scan(src.as_bytes(), &mut sink);
        let (refs, diags) = sink.into_parts();
        let mut out: Vec<String> = refs
            .iter()
            .map(|r| format!("{} {}", r.kind, r.spec))
            .collect();
        out.extend(diags.iter().map(|d| format!("! {}", &src[d.span.range()])));
        out
    }

    #[test]
    fn import_lines() {
        assert_eq!(
            refs("import { a, b as c } from \"./x.wgsl\";\nfn f() -> f32 { return a(); }\n"),
            ["import ./x.wgsl"]
        );
        assert_eq!(
            refs(
                "import {\n  Scene,\n  project, // the projection\n} from './scene.wgsl'\nimport \
                 { hash21 } from \"@vgpu/wgsl-std/hash\";\nimport * as noise from \
                 \"../noise.wgsl\";\nimport util from \"./util.wgsl\";\nimport \"./side.wgsl\";\n"
            ),
            [
                "import ./scene.wgsl",
                "import @vgpu/wgsl-std/hash",
                "import ../noise.wgsl",
                "import ./util.wgsl",
                "import ./side.wgsl",
            ]
        );
        assert_eq!(
            refs(
                "  import { a } from \"./a.wgsl\"; import { b } from \"./b.wgsl\";\nstruct S { x: \
                 f32 }\nimport { c } from \"./c.wgsl\";"
            ),
            ["import ./a.wgsl", "import ./b.wgsl", "import ./c.wgsl"]
        );
    }

    #[test]
    fn many_imports_on_one_line() {
        let src: String = (0..100).map(|i| format!("import \"{i}.wgsl\";")).collect();
        let mut sink = RefSink::new();
        scan(src.as_bytes(), &mut sink);
        let (refs, diags) = sink.into_parts();
        assert!(diags.is_empty(), "{diags:?}");
        assert_eq!(refs.len(), 100);
        assert_eq!(refs[99].spec.to_string(), "99.wgsl");
    }

    #[test]
    fn spans_cover_the_statement() {
        let src = "// head\nimport { a } from \"./a.wgsl\";\n";
        let mut sink = RefSink::new();
        scan(src.as_bytes(), &mut sink);
        let (refs, _) = sink.into_parts();
        assert_eq!(&src[refs[0].span.range()], "import { a } from \"./a.wgsl\"");
    }

    #[test]
    fn exports() {
        assert_eq!(
            refs(
                "export fn shade(p: vec2f) -> vec3f { return vec3f(p, 0.0); }\nexport struct \
                 Scene { time: f32 }\nexport const PI: f32 = 3.14;\nexport { shade };\n"
            ),
            Vec::<String>::new()
        );
        assert_eq!(
            refs("export { a, b } from \"./a.wgsl\";\nexport * from './b.wgsl';\n"),
            ["re_export ./a.wgsl", "re_export ./b.wgsl"]
        );
        assert_eq!(
            refs("export { a }\nimport { b } from \"./b.wgsl\";\n"),
            ["import ./b.wgsl"]
        );
    }

    #[test]
    fn comments_hide_import_lines() {
        assert_eq!(
            refs(
                "// import { a } from \"./a.wgsl\";\n/* import { b } from \"./b.wgsl\";\n /* \
                 nested */ import { c } from \"./c.wgsl\"; */\nimport /* names */ { d } /* from \
                 */ from /* here */ \"./d.wgsl\";\n"
            ),
            ["import ./d.wgsl"]
        );
        assert_eq!(
            refs("/* import { a } from \"./a.wgsl\";\n"),
            Vec::<String>::new()
        );
    }

    #[test]
    fn code_is_not_an_import() {
        assert_eq!(
            refs(
                "fn important() -> f32 { return 1.0; }\nlet x = a.import;\nvar exported: \
                 f32;\n@fragment fn main() -> @location(0) vec4f { return vec4f(1.0); }\n"
            ),
            Vec::<String>::new()
        );
    }

    #[test]
    fn unreadable_import_statements_are_recorded() {
        assert_eq!(
            refs("import package::util::hash;\nfn f() {}\n"),
            ["! import package"]
        );
        assert_eq!(
            refs("import super::scene::{ Scene, project };\n"),
            ["! import super"]
        );
        assert_eq!(refs("import { a } \"./a.wgsl\";"), ["! import { a } \""]);
        assert_eq!(
            refs("import { a } from \"./a.wgsl\nfn f() {}"),
            ["! import { a } from \"./a.wgsl"]
        );
        assert_eq!(
            refs("import { a } from \"\";"),
            ["! import { a } from \"\""]
        );
        assert_eq!(refs("import { a } from"), ["! import { a } from"]);
        assert_eq!(refs("import { a };"), ["! import { a }"]);
        assert_eq!(
            refs("import a::b;\nimport { c } from \"./c.wgsl\";\n"),
            ["import ./c.wgsl", "! import a"]
        );
        assert_eq!(
            refs(
                "#import \"./common.wgsl\"\n  #include <noise>\n#define import 1\n#if X\nfn f() \
                 {}\n"
            ),
            ["! #import \"./common.wgsl\"", "! #include <noise>"]
        );
        assert_eq!(
            refs("import { a }\nimport { b } from \"./b.wgsl\"\nimport { c } from \"./c.wgsl\""),
            ["import ./b.wgsl", "import ./c.wgsl", "! import { a }\n"]
        );
        assert_eq!(
            refs("export { a } from \"./a.wgsl\nfn f() {}"),
            ["! export { a } from \"./a.wgsl"]
        );
        assert_eq!(refs("export { a }"), Vec::<String>::new());
    }

    fn best_of(src: &[u8], n: usize) -> Duration {
        (0..n)
            .map(|_| {
                let t = Instant::now();
                let mut sink = RefSink::new();
                scan(std::hint::black_box(src), &mut sink);
                std::hint::black_box(sink.into_parts());
                t.elapsed()
            })
            .min()
            .unwrap_or_default()
    }

    #[test]
    fn scan_is_linear_on_one_line() {
        let units = [
            "import \"a\";",
            "import { a } from './a';",
            "export * from './a';",
        ];
        for unit in units {
            let mut n = 64;
            let mut small = unit.repeat(n);
            while best_of(small.as_bytes(), 3) < Duration::from_millis(2) && small.len() < 4 << 20 {
                n *= 2;
                small = unit.repeat(n);
            }
            let big = unit.repeat(8 * n);
            let mut ratio = f64::INFINITY;
            for _ in 0..8 {
                let s = best_of(small.as_bytes(), 2).as_secs_f64().max(1e-9);
                let b = best_of(big.as_bytes(), 1).as_secs_f64();
                ratio = ratio.min(b / s);
                if ratio <= 24.0 {
                    break;
                }
            }
            assert!(ratio <= 24.0, "super-linear on {unit:?}: ratio {ratio:.1}");
        }
    }

    #[test]
    fn arbitrary_bytes_do_not_panic() {
        for src in [
            &b"import"[..],
            b"import {",
            b"import \xff\xfe from \"\xff\"",
            b"export * from '",
            b"/*/ import",
            b"import { a } from \"x\" import",
            b"\"import\" 'export' from",
        ] {
            let mut sink = RefSink::new();
            scan(src, &mut sink);
        }
    }
}
