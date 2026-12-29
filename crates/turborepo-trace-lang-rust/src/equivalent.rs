//! Runtime equivalence for Rust files: ignore formatting, comments, and
//! simple doc prose; keep tokens, runnable doctests, and macro-visible
//! doc comments. Malformed or position-sensitive files never match.

use turborepo_trace_core::lexkit::brackets::Matches;

use crate::lexer::{BRACKETS, Tok, TokKind, tokenize_with_comments};

/// Compare compiler inputs, not raw file contents. Readers that consume bytes
/// (including `include_str!`) must still be invalidated separately.
pub fn runtime_equivalent(before: &str, after: &str) -> bool {
    let Some(old) = analyze(before, false, &|_, _| false) else {
        return false;
    };
    analyze(after, false, &|_, _| false).is_some_and(|new| old == new)
}

/// Compare the ordinary Cargo test build when the source graph has no
/// observable caller locations. Diagnostic positions are not test inputs.
pub fn test_equivalent(before: &str, after: &str, local_type: &dyn Fn(&str, &str) -> bool) -> bool {
    let Some(old) = analyze(before, true, local_type) else {
        return false;
    };
    analyze(after, true, local_type).is_some_and(|new| old == new)
}

/// Source observations are recorded during extraction so selection can check
/// unchanged dependencies and consumers without reopening the entire workspace.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Observer {
    /// The current module reads a source position.
    Position,
    /// A public helper or exported macro can report a caller's position.
    Caller,
    /// A consumer installs a panic hook.
    Hook,
    /// A consumer reads the panic location.
    Location,
    /// Removing documentation can prevent compilation.
    Docs,
    /// A local procedural macro can inspect doc attributes.
    Derive,
    /// A module-level type whose name is also a prelude derive.
    LocalType(String),
    /// Module names need not match filenames in this scope.
    Remapped,
}

impl turborepo_trace_core::Fact for Observer {
    const TAG: &'static str = "rust-observer:";
    type Decoded<'a> = Self;
    fn encode(&self) -> String {
        match self {
            Self::LocalType(name) => format!("{}type:{name}", Self::TAG),
            _ => format!("{}{:?}", Self::TAG, self),
        }
    }
    fn decode(text: &str) -> Option<Self> {
        match text.strip_prefix(Self::TAG)? {
            "Remapped" => Some(Self::Remapped),
            "Position" => Some(Self::Position),
            "Caller" => Some(Self::Caller),
            "Hook" => Some(Self::Hook),
            "Location" => Some(Self::Location),
            "Docs" => Some(Self::Docs),
            "Derive" => Some(Self::Derive),
            value if value.starts_with("type:") => Some(Self::LocalType(value[5..].to_owned())),
            _ => None,
        }
    }
}

pub(crate) fn observers(bytes: &[u8], tokens: &[Tok], mut emit: impl FnMut(Observer)) {
    let mut use_depth = None;
    let mut depth = 0usize;
    let mut types = std::collections::HashSet::new();
    let mut imported = std::collections::HashSet::new();
    let mut opaque = false;
    let mut position = false;
    let mut exported = false;
    let mut forwards_caller = false;
    let mut deny = false;
    let mut hook = false;
    let mut location = false;
    for (i, token) in tokens.iter().enumerate() {
        let prev = i.checked_sub(1).and_then(|k| tokens.get(k));
        let next = tokens.get(i + 1);
        if token.is_punct(b';') {
            use_depth = None;
        }
        // A type and a derive can share a name. Only record a local type
        // when this module cannot also import or re-export that derive.
        if token.is_ident(bytes, "use") {
            use_depth = Some(depth);
        }
        if use_depth == Some(0) {
            opaque |= token.is_punct(b'*');
            if let Some(name) = ident_word(bytes, token).filter(|name| builtin_derive(name)) {
                imported.insert(name);
            }
        }
        if depth == 0 {
            if matches!(
                ident_word(bytes, token),
                Some(b"enum" | b"struct" | b"union")
            ) && let Some(name) = next
                .and_then(|t| ident_word(bytes, t))
                .filter(|name| builtin_derive(name))
            {
                types.insert(name);
            }
            opaque |= token.is_ident(bytes, "macro_use") || token.is_ident(bytes, "include");
        }
        if token.is_punct(b'{') {
            depth += 1;
        }
        if token.is_punct(b'}') {
            depth = depth.saturating_sub(1);
        }
        match ident_word(bytes, token) {
            Some(b"deny" | b"forbid") => deny = true,
            // Cargo can enable missing_docs even if the source only promotes
            // warnings to errors. Do not require both settings in one file.
            Some(b"warnings" | b"missing_docs" | b"missing_docs_in_private_items") if deny => {
                emit(Observer::Docs)
            }
            Some(b"proc_macro_derive" | b"proc_macro_attribute" | b"proc_macro")
                if i >= 2 && tokens[i - 2].is_punct(b'#') && tokens[i - 1].is_punct(b'[') =>
            {
                emit(Observer::Derive)
            }
            Some(b"path")
                if next.is_some_and(|t| t.is_punct(b'='))
                    && prev.is_some_and(|t| t.is_punct(b'[') || t.is_punct(b',')) =>
            {
                emit(Observer::Remapped)
            }
            Some(b"track_caller") => forwards_caller = true,
            Some(b"macro_export") => exported = true,
            // Visibility can be followed by const, unsafe, extern or async.
            // Trait methods may have no explicit visibility at all.
            Some(b"pub" | b"trait") => exported |= !next.is_some_and(|t| t.is_punct(b'(')),
            Some(b"impl") => {
                exported |= tokens[i + 1..]
                    .iter()
                    .take(64)
                    .take_while(|t| !t.is_punct(b'{'))
                    .any(|t| t.is_ident(bytes, "for"))
            }
            Some(b"line" | b"column") => {
                let invocation = next.is_some_and(|t| t.is_punct(b'!'))
                    && tokens
                        .get(i + 2)
                        .is_some_and(|t| matches!(t.kind, TokKind::Punct(b'(' | b'{' | b'[')));
                position |= invocation
                    || (use_depth.is_some() && next.is_some_and(|t| t.is_ident(bytes, "as")));
            }
            Some(b"caller") => {
                position |=
                    prev.is_some_and(|t| t.is_punct(b':')) && next.is_some_and(|t| t.is_punct(b'('))
            }
            Some(b"set_hook" | b"update_hook") => {
                // A qualified name may use an alias. Only a closure that
                // explicitly discards the hook argument cannot inspect it.
                let ignores_info = tokens.get(i + 1..i + 10).is_some_and(|args| {
                    args[0].is_punct(b'(')
                        && args[1].is_ident(bytes, "Box")
                        && args[2].is_punct(b':')
                        && args[3].is_punct(b':')
                        && args[4].is_ident(bytes, "new")
                        && args[5].is_punct(b'(')
                        && args[6].is_punct(b'|')
                        && args[7].is_ident(bytes, "_")
                        && args[8].is_punct(b'|')
                });
                hook |= !ignores_info;
            }
            Some(b"location") => location |= next.is_some_and(|t| t.is_punct(b'(')),
            _ => {}
        }
    }
    if !opaque {
        let mut local: Vec<_> = types.difference(&imported).copied().collect();
        local.sort_unstable();
        for name in local {
            emit(Observer::LocalType(
                String::from_utf8_lossy(name).into_owned(),
            ));
        }
    }
    // A public wrapper can forward the original caller to a private helper
    // in a different module without reading Location itself.
    if position || (exported && forwards_caller) {
        emit(if exported {
            Observer::Caller
        } else {
            Observer::Position
        });
    }
    if hook {
        emit(Observer::Hook);
    }
    if location {
        emit(Observer::Location);
    }
}

// A derive's spelling is not its identity. Only trust prelude derives
// without a competing import, and serde derives explicitly imported from serde.
#[derive(Default)]
struct Imports<'a> {
    other: std::collections::HashSet<&'a [u8]>,
    serde: std::collections::HashSet<&'a [u8]>,
}

impl<'a> Imports<'a> {
    fn collect(src: &'a [u8], tokens: &[Tok], local_type: &dyn Fn(&str, &str) -> bool) -> Self {
        let mut imports = Self::default();
        let mut rest = tokens;
        while let Some(start) = rest.iter().position(|t| t.is_ident(src, "use")) {
            rest = &rest[start + 1..];
            let end = rest
                .iter()
                .position(|t| t.is_punct(b';'))
                .unwrap_or(rest.len());
            let path = &rest[..end];
            rest = &rest[end..];
            let direct_serde = path.first().is_some_and(|t| t.is_ident(src, "serde"))
                && path
                    .get(1..3)
                    .is_some_and(|sep| sep.iter().all(|t| t.is_punct(b':')))
                && path[3..].iter().all(|t| {
                    matches!(t.kind, TokKind::Punct(b'{' | b'}' | b','))
                        || (t.kind == TokKind::Ident && !t.is_ident(src, "as"))
                });
            // Resolve only direct imports of sibling types. Local imports
            // can re-export external macros, even under a prelude name.
            let sibling = path.first().is_some_and(|t| t.is_ident(src, "super"))
                && path
                    .get(1..3)
                    .is_some_and(|s| s.iter().all(|t| t.is_punct(b':')))
                && path
                    .get(4..6)
                    .is_some_and(|s| s.iter().all(|t| t.is_punct(b':')))
                && path[6..].iter().all(|t| {
                    matches!(t.kind, TokKind::Punct(b',' | b'{' | b'}'))
                        || (t.kind == TokKind::Ident && !t.is_ident(src, "as"))
                });
            for token in path {
                if let Some(name) = ident_word(src, token) {
                    if sibling
                        && builtin_derive(name)
                        && local_type(
                            std::str::from_utf8(path[3].bytes(src)).unwrap_or_default(),
                            std::str::from_utf8(name).unwrap_or_default(),
                        )
                    {
                        continue;
                    }
                    if direct_serde && matches!(name, b"Serialize" | b"Deserialize") {
                        imports.serde.insert(name);
                    } else {
                        imports.other.insert(name);
                    }
                }
            }
        }
        imports
    }
}

fn builtin_derive(name: &[u8]) -> bool {
    matches!(
        name,
        b"Debug"
            | b"Default"
            | b"Clone"
            | b"Copy"
            | b"Hash"
            | b"PartialEq"
            | b"Eq"
            | b"PartialOrd"
            | b"Ord"
    )
}

fn ordinary_attribute(src: &[u8], attr: &[Tok], imports: &Imports<'_>) -> bool {
    let Some(head) = attr.first().and_then(|tok| ident_word(src, tok)) else {
        return false;
    };
    match head {
        b"derive" => attr[1..]
            .iter()
            .filter_map(|tok| ident_word(src, tok))
            .all(|name| {
                !imports.other.contains(name)
                    && match name {
                        b"Serialize" | b"Deserialize" => imports.serde.contains(name),
                        _ if builtin_derive(name) => true,
                        _ => false,
                    }
            }),
        b"serde" | b"default" => true,
        b"cfg_attr" => {
            attr.get(4).is_some_and(|t| t.is_ident(src, "allow"))
                && attr.get(5).is_some_and(|t| t.is_punct(b'('))
                && attr
                    .get(6..attr.len().saturating_sub(2))
                    .is_some_and(|args| {
                        args.iter()
                            .all(|t| !matches!(t.kind, TokKind::Punct(b'(' | b')')))
                    })
        }
        b"tracing" => attr.get(3).is_some_and(|t| t.is_ident(src, "instrument")),
        _ => false,
    }
}

fn has_examples(docs: &[(usize, &str)], test: bool) -> bool {
    if !test {
        return docs.iter().any(|(_, comment)| possible_code(comment));
    }
    use pulldown_cmark::{CodeBlockKind, Event, Parser, Tag};
    let inner = |text: &str| text.starts_with("//!") || text.starts_with("/*!");
    for group in docs.chunk_by(|a, b| a.0 == b.0 && inner(a.1) == inner(b.1)) {
        if !group.iter().any(|(_, c)| possible_code(c)) {
            continue;
        }
        if group.iter().any(|(_, c)| c.starts_with("/*")) {
            return true;
        }
        // Rustdoc dedents the group, not each line independently. A flush
        // first line leaves a four-space code block indented by four spaces.
        let indent = group
            .iter()
            .map(|(_, comment)| &comment[3..])
            .filter(|line| !line.trim().is_empty())
            .map(|line| line.len() - line.trim_start_matches(' ').len())
            .min()
            .unwrap_or(0);
        let mut markdown = String::new();
        for &(_, comment) in group {
            let line = &comment[3..];
            markdown.push_str(line.get(indent..).unwrap_or_default());
            markdown.push('\n');
        }
        for event in Parser::new(&markdown) {
            if let Event::Start(Tag::CodeBlock(kind)) = event {
                match kind {
                    CodeBlockKind::Fenced(lang)
                        if matches!(lang.as_ref(), "text" | "ignore" | "toml") => {}
                    _ => return true,
                }
            }
        }
    }
    false
}

#[derive(PartialEq)]
struct Source<'a> {
    tokens: Vec<(&'a [u8], bool)>,
    docs: Vec<(usize, &'a str)>,
}

fn analyze<'a>(
    src: &'a str,
    test: bool,
    local_type: &dyn Fn(&str, &str) -> bool,
) -> Option<Source<'a>> {
    let bytes = src.as_bytes();
    let (mut tokens, mut issues, mut docs) = (Vec::new(), Vec::new(), Vec::new());
    tokenize_with_comments(bytes, &mut tokens, &mut issues, |next, span| {
        let comment = &src[span];
        if comment.starts_with("//!")
            || comment.starts_with("/*!")
            || (comment.starts_with("///") && !comment.starts_with("////"))
            || (comment.starts_with("/**") && !comment.starts_with("/***") && comment != "/**/")
        {
            docs.push((next, comment));
        }
    });
    if !issues.is_empty() || !balanced(&tokens) {
        return None;
    }
    let mates = BRACKETS
        .mates(tokens.len(), |i| tokens[i].kind)
        .unwrap_or_else(|| vec![None; tokens.len()]);
    if !test && sensitive(bytes, &tokens, &mates) {
        return None;
    }
    // Procedural attributes can inspect spans even without doc comments.
    if test && macro_attrs(bytes, &tokens, &mates, true, local_type) {
        return None;
    }
    // Rustdoc joins comments separated by attributes on the same item.
    // Map each group to the token following the entire attribute sequence.
    if test && !docs.is_empty() {
        let mut end = 0;
        for (next, _) in &mut docs {
            end = end.max(*next);
            while tokens.get(end).is_some_and(|t| t.is_punct(b'#')) {
                let open =
                    end + 1 + usize::from(tokens.get(end + 1).is_some_and(|t| t.is_punct(b'!')));
                if !tokens.get(open).is_some_and(|t| t.is_punct(b'[')) {
                    break;
                }
                end = mates.get(open).copied().flatten()? + 1;
            }
            *next = end;
        }
    }
    // Rustdoc joins attributes across comments and other attributes. Avoid
    // guessing which item a derive, proc macro or code block belongs to.
    if !docs.is_empty()
        && !has_examples(&docs, test)
        && (test || !macro_attrs(bytes, &tokens, &mates, false, local_type))
    {
        let calls = macro_calls(&tokens, &mates);
        // Comments arrive and macro calls are recorded in source order, and
        // calls do not overlap, so one forward cursor suffices.
        let mut call = 0;
        docs.retain(|&(next, _)| {
            while call < calls.len() && calls[call].1 < next {
                call += 1;
            }
            calls
                .get(call)
                .is_some_and(|&(start, end)| (start..=end).contains(&next))
        });
    }
    let code = tokens
        .iter()
        .enumerate()
        .map(|(i, token)| {
            // Joining punctuation can change the operator, even when the lexer
            // emits the same single-byte tokens. Preserve literal suffixes too.
            let joint = tokens.get(i + 1).is_some_and(|next| {
                if next.start != token.end {
                    return false;
                }
                match (token.kind, next.kind) {
                    (TokKind::Punct(a), TokKind::Punct(b)) => {
                        let delimiters = b"()[]{};,";
                        !delimiters.contains(&a) && !delimiters.contains(&b)
                    }
                    (TokKind::Num | TokKind::Str(_) | TokKind::Char, TokKind::Ident)
                    | (TokKind::Num, TokKind::Punct(b'.'))
                    | (TokKind::Punct(b'.'), TokKind::Num) => true,
                    _ => false,
                }
            });
            (&bytes[token.start as usize..token.end as usize], joint)
        })
        .collect();
    Some(Source { tokens: code, docs })
}

fn code_line(line: &str) -> bool {
    line.contains("```")
        || line.contains("~~~")
        || line.starts_with("    ")
        || line.trim_start_matches(' ').starts_with('\t')
}

fn possible_code(comment: &str) -> bool {
    let block = comment.starts_with("/**") || comment.starts_with("/*!");
    let body = &comment[3..];
    let body = if block {
        body.strip_suffix("*/").unwrap_or(body)
    } else {
        body
    };
    body.lines().any(|line| {
        code_line(line)
            || (block
                && line.trim_start().strip_prefix('*').is_some_and(|rest| {
                    code_line(rest) || rest.strip_prefix(' ').is_some_and(code_line)
                }))
    })
}

fn balanced(t: &[Tok]) -> bool {
    let mut st = Vec::new();
    for x in t {
        match x.kind {
            TokKind::Punct(b'(') => st.push(b')'),
            TokKind::Punct(b'[') => st.push(b']'),
            TokKind::Punct(b'{') => st.push(b'}'),
            TokKind::Punct(b @ (b')' | b']' | b'}')) if st.pop() != Some(b) => return false,
            _ => {}
        }
    }
    st.is_empty()
}

fn ident_word<'a>(src: &'a [u8], tok: &Tok) -> Option<&'a [u8]> {
    matches!(tok.kind, TokKind::Ident | TokKind::RawIdent).then(|| tok.bytes(src))
}

fn sensitive(src: &[u8], t: &[Tok], mates: &Matches) -> bool {
    let word = |i: usize| t.get(i).and_then(|x| ident_word(src, x));
    // A panic hook can read the location of an implicit bounds or arithmetic
    // check. We cannot infer operand types or the overflow profile here.
    // A top-level constant alone has no runtime checks, but a closure can.
    let mut executable = false;
    let mut attr_paren = None;
    let mut i = 0;
    while i < t.len() {
        let token = t[i];
        if token.is_punct(b'#') {
            let inner = t.get(i + 1).is_some_and(|x| x.is_punct(b'!'));
            let open = i + 1 + usize::from(inner);
            if t.get(open).is_some_and(|x| x.is_punct(b'[')) {
                let close = close_within(mates, open, t.len(), t.len().saturating_sub(1));
                if attr_visible(src, t, open + 1, close, mates) {
                    return true;
                }
                if word(open + 1).is_some() && t.get(open + 2).is_some_and(|x| x.is_punct(b'(')) {
                    attr_paren = Some(open + 2);
                }
            }
        }
        let name = word(i);
        executable |= name == Some(b"fn") || token.is_punct(b'|');
        if executable {
            let joined = |ch| {
                t.get(i + 1)
                    .is_some_and(|next| next.start == token.end && next.is_punct(ch))
            };
            match token.kind {
                // Includes unary negation and compound assignments. `->` is a return type.
                TokKind::Punct(b'+' | b'*' | b'/' | b'%') => return true,
                TokKind::Punct(b'-') if !joined(b'>') => return true,
                TokKind::Punct(ch @ (b'<' | b'>')) if joined(ch) => return true,
                _ => {}
            }
        }
        // Resuming a completed state machine can panic at its definition,
        // even when the body contains no explicit operation at all.
        if name == Some(b"track_caller")
            || (token.kind == TokKind::Ident && matches!(name, Some(b"async" | b"gen" | b"yield")))
        {
            return true;
        }
        if token.is_punct(b'!')
            && i > 0
            && word(i - 1).is_some()
            && matches!(
                t.get(i + 1).map(|next| next.kind),
                Some(TokKind::Punct(b'(' | b'[' | b'{'))
            )
        {
            return true;
        }
        if token.is_punct(b'(') {
            if attr_paren == Some(i) {
                attr_paren = None;
                i += 1;
                continue;
            }
            let prev_word = i.checked_sub(1).and_then(word);
            let fn_definition = prev_word.is_some() && i >= 2 && word(i - 2) == Some(b"fn");
            if fn_definition {
                i += 1;
                continue;
            }
            let previous = i.checked_sub(1).and_then(|j| t.get(j));
            if prev_word.is_some()
                || previous.is_some_and(|prev| {
                    prev.is_punct(b')') || prev.is_punct(b']') || prev.is_punct(b'>')
                })
            {
                return true;
            }
        }
        // An index can follow any expression, including a tuple field (`v.0`)
        // or a byte string. Bounds checks report the index's source location.
        if token.is_punct(b'[')
            && i > 0
            && matches!(
                t[i - 1].kind,
                TokKind::Ident
                    | TokKind::RawIdent
                    | TokKind::Num
                    | TokKind::Str(_)
                    | TokKind::Punct(b')' | b']' | b'}' | b'?' | b'>')
            )
        {
            return true;
        }
        i += 1;
    }
    false
}

fn close_within(mates: &Matches, open: usize, limit: usize, fallback: usize) -> usize {
    mates
        .get(open)
        .copied()
        .flatten()
        .filter(|&close| close < limit)
        .unwrap_or(fallback)
}

fn macro_calls(t: &[Tok], mates: &Matches) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut end = 0;
    for i in 1..t.len().saturating_sub(1) {
        if i <= end {
            continue;
        }
        if t[i].is_punct(b'!') && matches!(t[i - 1].kind, TokKind::Ident | TokKind::RawIdent) {
            let open =
                i + 1 + usize::from(matches!(t[i + 1].kind, TokKind::Ident | TokKind::RawIdent));
            if !matches!(
                t.get(open).map(|t| t.kind),
                Some(TokKind::Punct(b'(' | b'[' | b'{'))
            ) {
                continue;
            }
            let c = close_within(mates, open, t.len(), t.len().saturating_sub(1));
            out.push((i + 2, c));
            end = c;
        }
    }
    out
}

const BUILTINS: &str = concat!(
    "allow warn deny forbid expect cfg repr inline cold track_caller must_use deprecated ",
    "non_exhaustive test bench ignore should_panic path macro_export macro_use no_mangle ",
    "export_name link_section used link link_name global_allocator panic_handler ",
    "proc_macro proc_macro_derive proc_macro_attribute feature no_std no_main crate_name ",
    "crate_type windows_subsystem target_feature automatically_derived coverage naked optimize ",
    "start lang unsafe",
);
fn has_word(s: &str, w: &str) -> bool {
    s.split_whitespace().any(|x| x == w)
}

fn attr_visible(src: &[u8], t: &[Tok], start: usize, end: usize, _mates: &Matches) -> bool {
    let mut i = start;
    if t.get(i).is_some_and(|x| x.is_punct(b':')) {
        i += 2;
    }
    let Some(x) = t.get(i).filter(|_| i < end) else {
        return false;
    };
    if !matches!(x.kind, TokKind::Ident | TokKind::RawIdent) {
        return false;
    }
    let n = std::str::from_utf8(x.bytes(src)).unwrap_or("");
    if matches!(n, "clippy" | "rustfmt" | "diagnostic" | "rustdoc") {
        return false;
    }
    if matches!(n, "derive" | "cfg_attr" | "track_caller") {
        return true;
    }
    !(has_word(BUILTINS, n) || n.starts_with("rustc_"))
}

fn macro_attrs(
    src: &[u8],
    t: &[Tok],
    mates: &Matches,
    test: bool,
    local_type: &dyn Fn(&str, &str) -> bool,
) -> bool {
    if t.iter().any(|token| token.is_ident(src, "missing_docs")) {
        return true;
    }
    let imports = std::cell::LazyCell::new(|| Imports::collect(src, t, local_type));
    for i in 0..t.len() {
        if !t[i].is_punct(b'#') {
            continue;
        }
        let inner = t.get(i + 1).is_some_and(|x| x.is_punct(b'!'));
        let open = i + 1 + usize::from(inner);
        if !t.get(open).is_some_and(|x| x.is_punct(b'[')) {
            continue;
        }
        let close = close_within(mates, open, t.len(), t.len().saturating_sub(1));
        if test && ordinary_attribute(src, &t[open + 1..close], &imports) {
            continue;
        }
        if attr_visible(src, t, open + 1, close, mates) {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::{Observer, observers, runtime_equivalent};
    fn test_equivalent(before: &str, after: &str) -> bool {
        super::test_equivalent(before, after, &|_, _| false)
    }

    fn observes_position(src: &str) -> bool {
        let mut tokens = Vec::new();
        crate::lexer::tokenize(src.as_bytes(), &mut tokens, &mut Vec::new());
        let mut observed = false;
        observers(src.as_bytes(), &tokens, |o| {
            observed |= matches!(o, Observer::Caller | Observer::Position)
        });
        observed
    }

    #[test]
    fn rustdoc_removes_only_shared_indentation() {
        let docs = "///Example:\n///\n///    assert_eq!(1, 1);\npub fn value() {}";
        assert!(!test_equivalent(docs, &docs.replace("1, 1", "1, 2")));
    }

    #[test]
    fn crate_docs_do_not_hide_an_indented_item_example() {
        for attr in ["", "#![allow(dead_code)]\n"] {
            let docs = format!(
                "//! Crate docs.\n{attr}///     assert_eq!(1, 1);\n/// returns one\npub fn f() \
                 {{}}"
            );
            assert!(!test_equivalent(&docs, &docs.replace("1, 1", "1, 2")));
        }
    }

    #[test]
    fn inline_attributes_do_not_split_a_rustdoc_example() {
        let docs = "/// Example:\n///\n#[inline]\n///     assert_eq!(1, 1);\npub fn f() {}";
        assert!(!test_equivalent(docs, &docs.replace("1, 1", "1, 2")));
    }

    #[test]
    fn a_type_can_share_a_name_with_a_reexported_macro() {
        for (code, plain) in [
            ("pub enum Default { A }", true),
            ("pub enum Default { A } pub use custom::Default;", false),
            (
                "pub use custom::Foo as Default; pub enum Default { A }",
                false,
            ),
            ("pub use custom::*; pub enum Default { A }", false),
        ] {
            let mut tokens = Vec::new();
            crate::lexer::tokenize(code.as_bytes(), &mut tokens, &mut Vec::new());
            let mut facts = Vec::new();
            observers(code.as_bytes(), &tokens, |fact| facts.push(fact));
            assert_eq!(
                facts.contains(&Observer::LocalType("Default".into())),
                plain,
                "{code}"
            );
        }
    }

    #[test]
    fn local_imports_may_reexport_external_derive_macros() {
        for from in ["crate", "self", "super"] {
            let code = format!("use {from}::Debug;\n/// old\n#[derive(Debug)] struct X;");
            assert!(!test_equivalent(&code, &code.replace("old", "new")));
        }
    }

    #[test]
    fn an_attribute_macro_can_observe_spans_without_docs() {
        let source = "use custom::stamp; #[stamp] pub struct Value;";
        assert!(!test_equivalent(source, &format!("\n{source}")));
    }

    #[test]
    fn imported_derives_can_read_documentation() {
        for import in [
            "use custom::Serialize;",
            "use custom::Other as Serialize;",
            "use custom::*;",
            "",
        ] {
            let source = format!("{import}\n/// old\n#[derive(Serialize)] struct Value;");
            assert!(
                !test_equivalent(&source, &source.replace("old", "new")),
                "{import}"
            );
        }
        let source = "use custom::Debug;\n/// old\n#[derive(Debug)] struct Value;";
        assert!(!test_equivalent(source, &source.replace("old", "new")));
    }

    #[test]
    fn doc_lints_keep_removed_documentation() {
        let source = "#![deny(missing_docs)]\n/// API docs\npub fn value() { helper(); }";
        assert!(!test_equivalent(
            source,
            &source.replace("/// API docs\n", "")
        ));
        let source = source.replace("helper();", "");
        assert!(!runtime_equivalent(
            &source,
            &source.replace("/// API docs\n", "")
        ));
    }

    #[test]
    fn test_build_keeps_runnable_examples_and_macro_inputs() {
        let code = "#[derive(Debug)] struct Value; fn f() { assert_eq!(compute(), 1); }";
        for prose in [
            "//! 1. Example\n//!    continued\n",
            "/// ```text\n/// sample\n/// ```\n",
            "// header\n",
        ] {
            assert!(test_equivalent(&format!("{prose}{code}"), code));
        }
        for example in [
            "/// ```rust\n/// panic!();\n/// ```\n",
            "/// Example:\n///\n///     panic!();\n",
            "/// ```no_run\n/// panic!();\n/// ```\n",
        ] {
            assert!(!test_equivalent(&format!("{example}{code}"), code));
        }
        assert!(!test_equivalent(
            "/// old\n#[derive(Custom)] struct X;",
            "#[derive(Custom)] struct X;"
        ));
        assert!(!test_equivalent("m!{/// test\nfn f(){}}", "m!{fn f(){}}"));
        assert!(!test_equivalent(
            "fn f(){assert_eq!(n(), 1);}",
            "fn f(){assert_eq!(n(), 2);}"
        ));
    }

    #[test]
    fn only_macro_declarations_mark_a_package_as_a_proc_macro() {
        for (src, expected) in [
            ("struct Target { proc_macro: bool }", false),
            ("#[proc_macro] pub fn run() {}", true),
            ("#[proc_macro_attribute] pub fn stamp() {}", true),
            ("#[proc_macro_derive(Debug)] pub fn custom() {}", true),
        ] {
            let mut tokens = Vec::new();
            crate::lexer::tokenize(src.as_bytes(), &mut tokens, &mut Vec::new());
            let mut facts = Vec::new();
            observers(src.as_bytes(), &tokens, |fact| facts.push(fact));
            assert_eq!(facts.contains(&Observer::Derive), expected, "{src}");
        }
    }

    #[test]
    fn observations_are_code_not_mentions() {
        for code in [
            "use std::{line as here};",
            "fn f() { use std::line as here; let _ = here!(); }",
            "let n = r#column!();",
            "Location:: /* location */ caller()",
            "macro_rules! m { () => { line!() } }",
        ] {
            assert!(observes_position(code), "{code}");
        }
        assert!(!observes_position(
            r#"// column!()
            let n = Point { line: line as u32 }; if line != 0 { print!("line!()"); }"#
        ));
    }

    #[test]
    fn comments_formatting_and_removed_prose_are_inert() {
        let before =
            "//! Module prose.\nfn f( ) -> u32 { // hi\n let x = 1; /* there */ x }\n//\n/**/\n";
        let after = "fn f() -> u32 {\n    let x = 1;\n    x\n}\n";
        assert!(runtime_equivalent(before, after));
        assert!(runtime_equivalent("fn f(){}", "fn f() {}\n"));
        assert!(runtime_equivalent(
            "/* a /* b */ c */ fn f() {}",
            "fn f() {}"
        ));
    }

    #[test]
    fn tokens_strings_and_joint_punctuation_are_preserved() {
        assert!(!runtime_equivalent(
            "const S: &str = \"a b\";",
            "const S: &str = \"ab\";"
        ));
        assert!(!runtime_equivalent(
            "const S: &str = \"// x\";",
            "const S: &str = \"\";"
        ));
        assert!(!runtime_equivalent("fn f(){a::b();}", "fn f(){a : : b();}"));
        assert!(!runtime_equivalent("fn f(){a->b;}", "fn f(){a - > b;}"));
        assert!(!runtime_equivalent("fn f(){a&&b;}", "fn f(){a & & b;}"));
        assert!(runtime_equivalent(
            "fn f(){ let s = r#\"a\"#; let c = '\\''; }",
            "fn f(){let s=r#\"a\"#;let c='\\'';}"
        ));
    }

    #[test]
    fn runnable_doctests_and_macro_visible_docs_are_preserved() {
        assert!(!runtime_equivalent(
            "/// ```\n/// assert_eq!(1 + 1, 2);\n/// ```\nfn f() {}\n",
            "fn f() {}\n"
        ));
        assert!(!runtime_equivalent(
            "/// ```ignore\n/// x\n/// ```\nfn f() {}\n",
            "fn f() {}\n"
        ));
        assert!(!runtime_equivalent(
            "/// Example:\n///\n///     panic!();\nfn f() {}",
            "fn f() {}"
        ));
        assert!(!runtime_equivalent(
            "/**\n * Example:\n *\n *     assert_eq!(1, 1);\n */\npub fn f() {}\n",
            "/**\n * Example:\n *\n *     assert_eq!(1, 2);\n */\npub fn f() {}\n"
        ));
        assert!(!runtime_equivalent(
            "/*!\n * ```\n * assert_eq!(1, 1);\n * ```\n */\nfn f() {}\n",
            "fn f() {}\n"
        ));
        assert!(runtime_equivalent(
            "/**\n * old prose\n */\npub fn f() {}\n",
            "/**\n * new prose\n */\npub fn f() {}\n"
        ));
        assert!(!runtime_equivalent("m!{/// old\nfn f(){}}", "m!{fn f(){}}"));
        assert!(!runtime_equivalent(
            "#[derive(MyDerive)]\n/// old\nstruct S;\n",
            "#[derive(MyDerive)]\n/// new\nstruct S;\n"
        ));
        assert!(!runtime_equivalent(
            "#[my_attr]\n/// old\nfn f() {}\n",
            "#[my_attr]\n/// new\nfn f() {}\n"
        ));
        assert!(!runtime_equivalent(
            "#[derive(Debug)]\n/// old\nstruct S;\n",
            "#[derive(Debug)]\n/// new\nstruct S;\n"
        ));
        assert!(!runtime_equivalent(
            "m! { /// old\n fn f() {} }",
            "m! { /// new\n fn f() {} }"
        ));
    }

    #[test]
    fn malformed_and_position_sensitive_sources_are_rejected() {
        assert!(!runtime_equivalent("fn f() {}", "fn f() {"));
        assert!(!runtime_equivalent("/* x", "/* x"));
        assert!(!runtime_equivalent(
            "const S: &str = \"x;",
            "const S: &str = \"x;"
        ));
        assert!(!runtime_equivalent(
            "fn f() { let x = line!(); }",
            "fn f() {\n    let x = line!();\n}"
        ));
        assert!(!runtime_equivalent(
            "fn f() { let x = r#line!(); }",
            "fn f() {\n    let x = r#line!();\n}"
        ));
        assert!(!runtime_equivalent(
            "fn f() { let x = r#column!(); }",
            "fn f() {\n    let x = r#column!();\n}"
        ));
        assert!(!runtime_equivalent(
            "use std::line as source_line; pub fn value() -> u32 { source_line!() }",
            "use std::line as source_line; pub fn value() -> u32 {\n\n    source_line!()\n}"
        ));
        assert!(!runtime_equivalent(
            "use core::column as source_column; fn f() -> u32 { source_column!() }",
            "use core::column as source_column;\nfn f() -> u32 {\n    source_column!()\n}"
        ));
        assert!(!runtime_equivalent(
            "use std::{line as source_line}; fn f() -> u32 { source_line!() }",
            "use std::{line as source_line};\nfn f() -> u32 {\n    source_line!()\n}"
        ));
        assert!(!runtime_equivalent(
            "use std::line as r#source_line; fn f() -> u32 { r#source_line!() }",
            "use std::line as r#source_line;\nfn f() -> u32 {\n    r#source_line!()\n}"
        ));
        assert!(runtime_equivalent(
            "use std::line as source_line;\nfn f() {}",
            "use std::line as source_line; fn f() {}"
        ));
        assert!(runtime_equivalent(
            "use std::line as source_line;\nfn f() { let _ = source_line != 2; }",
            "use std::line as source_line;\nfn f() { let _ = source_line!=2; }"
        ));
        assert!(!runtime_equivalent(
            "fn f() { let x = Location::caller(); }",
            "fn f() { let x = Location::caller(); }"
        ));
        assert!(!runtime_equivalent(
            "#[track_caller]\nfn f() {}",
            "#[track_caller]\nfn f() {}"
        ));
    }

    #[test]
    fn signed_exponent_whitespace_is_a_code_change() {
        assert!(!runtime_equivalent(
            "const X: f64 = 1e+2;",
            "const X: f64 = 1e + 2;"
        ));
        assert!(!runtime_equivalent(
            "const X: f64 = 1e-2;",
            "const X: f64 = 1e - 2;"
        ));
        assert!(!runtime_equivalent(
            "const X: f64 = 1.5e+2;",
            "const X: f64 = 1.5e+ 2;"
        ));
        assert!(!runtime_equivalent(
            "const X: f64 = 1e+_2;",
            "const X: f64 = 1e+ _2;"
        ));
        assert!(!runtime_equivalent(
            "const X: f64 = 1E-_2;",
            "const X: f64 = 1E- _2;"
        ));
        assert!(!runtime_equivalent(
            "use std::panic::Location as Here; pub fn at() -> u32 { Here::caller().line() }",
            "use std::panic::Location as Here;\npub fn at() -> u32 { Here::caller().line() }"
        ));
        assert!(runtime_equivalent(
            "const X: f64 = 1e+2;",
            "const X: f64=1e+2;"
        ));
        assert!(runtime_equivalent(
            "const X: u32 = 0x1e+2;",
            "const X: u32 = 0x1e + 2;"
        ));
    }

    #[test]
    fn nested_builtin_attributes_with_docs_stay_linear() {
        let depth = 50_000;
        let mut before = String::from("/// prose\n");
        for _ in 0..depth {
            before.push_str("#[allow(");
        }
        before.push('x');
        for _ in 0..depth {
            before.push_str(")]");
        }
        let after = before.replacen("/// prose", "/// other", 1);
        let start = std::time::Instant::now();
        assert!(runtime_equivalent(&before, &after));
        assert!(
            start.elapsed() < std::time::Duration::from_secs(20),
            "nested attributes took {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn macro_calls_are_never_text_only() {
        assert!(!runtime_equivalent("m!(); /// old\n", "m!(); /// new\n"));
        assert!(!runtime_equivalent(
            "#[export_name = concat!(\"a\", line!())]\npub fn f() {}",
            "#[export_name = concat!(\"a\",  line!())]\npub fn f() {}"
        ));
        assert!(runtime_equivalent(
            "#[allow(unused)]\n/// old\nfn f() {}",
            "#[allow(unused)]\n/// new\nfn f() {}"
        ));
    }

    #[test]
    fn moving_resumable_code_changes_generated_panic_locations() {
        for source in [
            "pub async fn f() {}",
            "fn f() { let _ = async move {}; }",
            "fn f() { let _ = async || {}; }",
            "fn f() { let _ = gen { yield 1; }; }",
        ] {
            assert!(
                !runtime_equivalent(source, &format!("\n{source}")),
                "{source}"
            );
        }
        assert!(runtime_equivalent("fn r#async() {}", "\nfn r#async() {}"));
    }

    #[test]
    fn moving_arithmetic_can_change_the_panic_location() {
        for expression in [
            "a / b", "a % b", "a + b", "a - b", "a * b", "-a", "a << b", "a >> b", "a /= b",
            "a %= b", "a += b", "a -= b", "a *= b", "a <<= b", "a >>= b",
        ] {
            let source = format!("pub fn f(mut a: i32, b: i32) {{ let _ = {expression}; }}");
            for moved in [format!("\n{source}"), format!("  {source}")] {
                assert!(!runtime_equivalent(&source, &moved), "{expression}");
            }
        }
    }

    #[test]
    fn moving_an_index_can_change_the_panic_location() {
        for source in [
            "pub fn at(v: &[u32], i: usize) -> u32 { v[i] }",
            "pub fn at(v: &[u32], i: usize) -> u32 { (v)[i] }",
            "pub fn at(v: (&[u32],), i: usize) -> u32 { v.0[i] }",
            "pub fn at(v: &[u32], i: usize) -> u32 { let x = { v }[i]; x }",
            "pub fn at(v: Option<&[u32]>, i: usize) -> Option<u32> { let _ = v?[i]; None }",
            "pub fn at(v: &[[u32; 1]], i: usize) -> u32 { v[i][0] }",
            "pub fn at(i: usize) -> u8 { b\"abc\"[i] }",
        ] {
            assert!(
                !runtime_equivalent(source, &format!("\n{source}")),
                "{source}"
            );
        }
    }

    #[test]
    fn doc_filtering_among_statements_stays_linear() {
        let before = "const X: u32 = 1; /// prose\n".repeat(100_000);
        let after = "const X: u32 = 1; /// other\n".repeat(100_000);
        let start = std::time::Instant::now();
        assert!(runtime_equivalent(&before, &after));
        assert!(
            start.elapsed() < std::time::Duration::from_secs(20),
            "doc filtering took {:?}",
            start.elapsed()
        );
    }
}
