//! The shared import model returned by `turborepo_trace_lang_js::imports`.

use std::path::Path;

use turborepo_trace_core::RefKind;
use turborepo_trace_lang_js::{CommentKind, imports};

fn slices(source: &str, span: turborepo_trace_core::Span) -> &str {
    &source[span.range()]
}

#[test]
fn imports_carry_spans_kinds_types_and_comments() {
    let source = "\
// lead
import type { A } from './types';
/* block */
import value from \"./value\";
export type { B } from './re';
const cjs = require('../cjs');
const dyn = import('./dyn');
";
    let found = imports(source.as_bytes(), Path::new("file.ts"));

    let summary: Vec<_> = found
        .imports
        .iter()
        .map(|import| {
            (
                import.kind,
                import.specifier.to_string(),
                import.is_type_only(),
                slices(source, import.statement_span),
                slices(source, import.specifier_span),
            )
        })
        .collect();
    assert_eq!(
        summary,
        [
            (
                RefKind::Import,
                "./types".to_string(),
                true,
                "import type { A } from './types'",
                "'./types'",
            ),
            (
                RefKind::Import,
                "./value".to_string(),
                false,
                "import value from \"./value\"",
                "\"./value\"",
            ),
            (
                RefKind::ReExport,
                "./re".to_string(),
                true,
                "export type { B } from './re'",
                "'./re'",
            ),
            (
                RefKind::Require,
                "../cjs".to_string(),
                false,
                "require('../cjs')",
                "'../cjs'",
            ),
            (
                RefKind::DynamicImport,
                "./dyn".to_string(),
                false,
                "import('./dyn')",
                "'./dyn'",
            ),
        ]
    );

    let comments: Vec<_> = found
        .comments
        .iter()
        .map(|comment| {
            (
                comment.kind,
                slices(source, comment.span),
                comment.content(source.as_bytes()),
            )
        })
        .collect();
    assert_eq!(
        comments,
        [
            (CommentKind::Line, "// lead", b" lead".as_slice()),
            (CommentKind::Block, "/* block */", b" block ".as_slice()),
        ]
    );
}

#[test]
fn comments_inside_strings_templates_regexes_and_jsx_are_not_comments() {
    let source = r#"const a = "// string";
const b = `/* template */`;
const c = /\/\//;
// real line
const d = <p>// jsx text</p>;
const e = `${1 /* in template */}`;
/* real block */
"#;
    let found = imports(source.as_bytes(), Path::new("file.jsx"));
    let comments: Vec<_> = found
        .comments
        .iter()
        .map(|comment| (comment.kind, slices(source, comment.span)))
        .collect();
    assert_eq!(
        comments,
        [
            (CommentKind::Line, "// real line"),
            (CommentKind::Block, "/* in template */"),
            (CommentKind::Block, "/* real block */"),
        ]
    );
}

#[test]
fn keeps_the_existing_type_only_policy() {
    let source = "\
/// <reference path=\"./r.d.ts\" />
import { type Inline } from './inline';
import type T = require('./t');
export type { X } from './x';
";
    let found = imports(source.as_bytes(), Path::new("file.ts"));
    let summary: Vec<_> = found
        .imports
        .iter()
        .map(|import| {
            (
                import.kind,
                import.specifier.to_string(),
                import.is_type_only(),
                slices(source, import.statement_span),
                slices(source, import.specifier_span),
            )
        })
        .collect();
    assert_eq!(
        summary,
        [
            (
                RefKind::Import,
                "./r.d.ts".to_string(),
                true,
                "/// <reference path=\"./r.d.ts\" />",
                "\"./r.d.ts\"",
            ),
            (
                RefKind::Import,
                "./inline".to_string(),
                false,
                "import { type Inline } from './inline'",
                "'./inline'",
            ),
            (
                RefKind::Require,
                "./t".to_string(),
                true,
                "import type T = require('./t')",
                "'./t'",
            ),
            (
                RefKind::ReExport,
                "./x".to_string(),
                true,
                "export type { X } from './x'",
                "'./x'",
            ),
        ]
    );

    let declaration = "import './side';\nexport { x } from './x';\n";
    let found = imports(declaration.as_bytes(), Path::new("file.d.ts"));
    assert!(
        found.imports.iter().all(|import| import.is_type_only()),
        "every import of a declaration file is type-only"
    );
}

#[test]
fn returns_comments_from_a_file_without_imports() {
    let source = "// only\n/* two */\n";
    let found = imports(source.as_bytes(), Path::new("file.ts"));
    assert!(found.imports.is_empty());
    let comments: Vec<_> = found
        .comments
        .iter()
        .map(|comment| comment.content(source.as_bytes()))
        .collect();
    assert_eq!(comments, [b" only".as_slice(), b" two ".as_slice()]);
}

#[test]
fn reports_an_evaluated_specifier_and_its_expression_span() {
    let source = "const p = './dep';\nrequire(p);\n";
    let found = imports(source.as_bytes(), Path::new("file.js"));
    assert_eq!(found.imports.len(), 1);
    let import = &found.imports[0];
    assert_eq!(import.kind, RefKind::Require);
    assert_eq!(import.specifier.to_string(), "./dep");
    assert_eq!(slices(source, import.statement_span), "require(p)");
    assert_eq!(slices(source, import.specifier_span), "p");
}

#[test]
fn leaves_out_module_string_guesses() {
    let source = "const routes = { a: './pages/a.js' };\nimport './real';\n";
    let found = imports(source.as_bytes(), Path::new("file.js"));
    let specs: Vec<_> = found
        .imports
        .iter()
        .map(|import| import.specifier.to_string())
        .collect();
    assert_eq!(specs, ["./real"]);
    assert_eq!(slices(source, found.imports[0].specifier_span), "'./real'");
}
