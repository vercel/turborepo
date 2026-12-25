//! The import model of one JavaScript or TypeScript file.
//!
//! [`imports`] is the shared entry point for callers that need a file's module
//! references with their source spans, type-only flags and comments. It uses
//! the same token extractor as `turbo trace` ([`crate::extract::scan`]) rather
//! than a second parser and resolver beside it.
//!
//! The imports are the file's module loads and re-exports: static `import` and
//! `export ... from` declarations, `require` calls and dynamic `import()`
//! calls, including a reference whose specifier was evaluated or is a pattern.
//! Module strings the deep pass guesses in data are not imports and are left
//! out. Comments are every JavaScript comment in the file, in source order,
//! with both the whole comment and its content span.

use std::path::Path;

use turborepo_trace_core::{Base, RefFlags, RefKind, Span, Specifier, Uncertainty};

use crate::{
    extract::{self, MODULE_STRING_BASE},
    lexer::Dialect,
};

/// One module reference in a file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Import<'s> {
    /// The kind of module reference: [`RefKind::Import`],
    /// [`RefKind::ReExport`], [`RefKind::Require`] or
    /// [`RefKind::DynamicImport`].
    pub kind: RefKind,
    /// The module specifier as written or evaluated.
    pub specifier: Specifier<'s>,
    /// The import declaration or call span.
    pub statement_span: Span,
    /// The specifier literal or argument expression.
    pub specifier_span: Span,
    /// The directory a relative specifier is anchored to.
    pub base: Base,
    /// Qualifiers on the reference, including [`RefFlags::TYPE_ONLY`].
    pub flags: RefFlags,
    /// Set when the extractor knows the specifier is uncertain (computed,
    /// partial, aliased loader, ...).
    pub uncertainty: Option<Uncertainty>,
}

impl Import<'_> {
    /// Whether the reference is type-only (`import type`, `export type`, a
    /// declaration file, ...).
    pub fn is_type_only(&self) -> bool {
        self.flags.contains(RefFlags::TYPE_ONLY)
    }
}

/// Whether a comment is a line comment (`// ...`) or a block comment
/// (`/* ... */`).
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum CommentKind {
    /// A `// ...` comment, ending at the line terminator.
    Line,
    /// A `/* ... */` comment.
    Block,
}

/// One comment in a source file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Comment {
    /// The whole comment, delimiters included.
    pub span: Span,
    /// The comment's content, delimiters excluded.
    pub content_span: Span,
    /// Whether the comment is a line or block comment.
    pub kind: CommentKind,
}

impl Comment {
    /// The bytes of the comment's content in `src`.
    pub fn content<'a>(&self, src: &'a [u8]) -> &'a [u8] {
        self.content_span.slice(src).unwrap_or_default()
    }
}

/// The imports and comments of one file.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Imports<'s> {
    /// Module references in source order.
    pub imports: Vec<Import<'s>>,
    /// Comments in source order.
    pub comments: Vec<Comment>,
}

/// Extracts the imports and comments of a JavaScript or TypeScript file.
///
/// The dialect (`ts`, `jsx`, `d.ts`) and `__filename` value come from `path`.
pub fn imports<'s>(src: &'s [u8], path: &Path) -> Imports<'s> {
    let mut collected = extract::scan_imports(
        src,
        Dialect::from_path(path),
        path.file_name().and_then(|name| name.to_str()),
    );
    let mut imports = Vec::new();
    for (index, reference) in collected.extraction.refs.drain(..).enumerate() {
        if !matches!(
            reference.kind,
            RefKind::Import | RefKind::ReExport | RefKind::Require | RefKind::DynamicImport
        ) || reference.base == Base::Language(MODULE_STRING_BASE)
        {
            continue;
        }
        let spans = collected
            .spans
            .get(index)
            .copied()
            .unwrap_or(extract::RefSpans {
                statement: reference.span,
                specifier: reference.span,
            });
        imports.push(Import {
            kind: reference.kind,
            specifier: reference.spec,
            statement_span: spans.statement,
            specifier_span: spans.specifier,
            base: reference.base,
            flags: reference.flags,
            uncertainty: reference.uncertainty,
        });
    }
    Imports {
        imports,
        comments: collected.comments,
    }
}
