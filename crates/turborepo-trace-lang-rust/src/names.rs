//! The strings of a Rust file that can be pieces of a path, for the bound on
//! reads with a computed path (`turborepo_trace_graph::names`).
//!
//! `std::fs::read(path)` with `path` a parameter, a field or the result of a
//! helper is a read the extractor cannot evaluate. The path is still text that
//! the running code assembled, so a change query bounds the read by the
//! path-like strings of the code loaded with it. This module is the Rust half
//! of the collection: one pass over the tokens, a pure function of the file's
//! text. Which strings are names is decided by the predicate every language
//! shares (`turborepo_trace_core::names`), so that a Rust string and a JS
//! string of the same shape name the same files.
//!
//! What is collected:
//!
//! | Fact | Source |
//! |---|---|
//! | a name | every string literal (plain, raw, byte and C strings). In a macro call the placeholders of a format string are holes ([`HOLE`]): `format!("configs/{name}.yaml")` names `configs` |
//! | a bare word | the literal is a direct argument of a function that takes pieces of a path (`.join`, `.push`, `Path::new`, `PathBuf::from`, `fs::read`, `File::open`, ...; by name, on any receiver): `dir.join("fixtures").join(name)`. Consecutive literal arguments of a joining call (or its segment list) and chained literal joins are one literal, joined with `/`: `dir.join("src").join("routes.rs")` is `src/routes.rs`, which names far less than `src` |
//! | [`Names::anchored`] | a use of the crate's own location: `env!("CARGO_MANIFEST_DIR")`, `std::env::var("CARGO_MANIFEST_DIR")` and `file!()`. See "Where the location goes" |
//! | [`Names::cwd`] | `std::env::current_dir` (not `command.current_dir(dir)`, which sets that of a process it starts), a string that is the working directory (`"."`, `"./"`; not one that is only held against other text or joined onto a path: `name.starts_with("./")`, `"." => …`, `dir.join(".")`), and every file with tests (see "Tests run in the package directory") |
//! | [`Names::ups`] | the parent steps that are not part of a followed path: `..` segments of the strings (not of one that is only compared: `".." => …`), `.parent()` and `.pop()` (not on a name declared as a collection: `let mut queue = vec![…]`), `Path::parent`, `Component::ParentDir`; `.ancestors()` reaches any directory above |
//!
//! # Where the location goes
//!
//! `CARGO_MANIFEST_DIR` is the directory of the package's `Cargo.toml`, in
//! whatever file of the crate it is used. An entry is relative to it, and the
//! query resolves it against the crate of the file
//! (`turborepo_trace::rustnames`). `file!()` is a path to the file itself; it
//! is taken as the crate's directory too, which lies at or above the file's
//! and so names at least as much.
//!
//! The location is followed as far as the code spells where it goes:
//!
//! - through the expression it is in: `Path::new(…)`, `PathBuf::from(…)`,
//!   `concat!(…, "/literal")`, `.join("literal")`, `.parent()`,
//!   `.and_then(Path::parent)`, and the methods that leave a path as it is
//!   (`.unwrap()`, `.to_path_buf()`, `.canonicalize()`, ...);
//! - through a `let`, `const` or `static` whose value is such a path, to the
//!   uses of the name (a `let` up to the end of its function, and not one that
//!   is assigned again); `name.pop()` and `name.push("literal")` move the path
//!   a `let` holds, and a loop that pops it reaches any directory above;
//! - through a function without parameters whose body is such a path (`fn
//!   fixtures() -> PathBuf { … }`), or that only chooses between spellings of
//!   the location (the variable as cargo sets it when the test runs, else as it
//!   was when the test was built), to its calls.
//!
//! Where the path leaves what is followed (it is handed to a function, joined
//! with a segment that is not a literal, returned) it names everything at or
//! below the directory it has there: that is the entry. A `let` and a function
//! that only this file calls add no entry of their own: their uses say where
//! each of them leaves. A function that other code can call (`pub`, a module
//! with a child in another file, a name used other than in a call) does.
//!
//! # The parent steps that can reach a path
//!
//! Code the path is handed to can raise it. The entry is raised by the parent
//! steps of the functions it can be handed to (`Scan::reach`): the one it is
//! used in, those that call that one for its result, those that one calls with
//! the path among the arguments (`Scan::hands_on`), and so on, by name, inside
//! the inline module the use is in (the file, for a use outside one); and by
//! the steps outside any function. The
//! entry then says where it is ([`Anchored::raised`]): the query does not
//! raise it by every parent step of the file, as it does for a language whose
//! tests are files of their own.
//!
//! The tests of a Rust file are a module of it, next to the code they test. A
//! path that code outside the module raises is not seen, like one that another
//! file raises.
//!
//! # Code that only the tests have
//!
//! An item with `#[cfg(test)]`, a `#[test]` function (of any harness) and a
//! file below `tests/` or `benches/` are compiled for the tests of their own
//! crate only: a crate that depends on the crate is built without them. Their
//! names are a fact of their own (`turborepo_trace_core::names::TEST_TAG`,
//! [`names_by_build`]), which the query counts for the tests of that crate
//! only. So the fixtures that the unit tests of a library name do not select
//! the tests of everything that links the library.
//!
//! A module in a file of its own that the crate only declares for tests
//! (`#[cfg(test)] mod tests;`) does not say so itself. Its declaration does:
//! the extractor marks the reference (`RefFlags::TEST`), and the query takes
//! all the names of a file that only such declarations reach as names of the
//! crate's own tests.
//!
//! # Tests run in the package directory
//!
//! `cargo test` runs a package's tests in the package directory, and a
//! relative path needs no string to name what is there: `"."`, a name taken
//! from a directory listing, an empty prefix. So the tests of a crate that are
//! loaded with a read that can't be evaluated are taken to read anything below
//! the package directory: the code that only the tests have uses the working
//! directory, whatever it spells. The crate's own sources are inputs of its
//! tests anyway; what this adds are the other files of the package directory.
//!
//! What is left out, because the string never becomes a path:
//!
//! - the message of a failure, a log line or an error: direct arguments of
//!   `panic!`, `unreachable!`, `todo!`, `unimplemented!`, `print!`, `println!`,
//!   `eprint!`, `eprintln!`, `trace!`, `debug!`, `info!`, `warn!`, `error!`,
//!   `bail!`, `anyhow!`, and of `.expect(…)`, `.context(…)`, `.wrap_err(…)`;
//! - the strings of attributes that hold no value of the program: `doc`, `cfg`,
//!   `deprecated`, the lint levels, `must_use`, `ignore`, `should_panic`, and
//!   the display format of an error (`#[error("…")]`);
//! - the arguments of `include!`, `include_str!`, `include_bytes!`, `env!`,
//!   `option_env!` and `cfg!`: references and names of variables, which the
//!   extractor reads.
//!
//! Not seen: strings built from fragments none of which is a name, identifiers
//! used as path segments, text that is not in the scanned files (the
//! environment, a crate that is not in the repository), a location that
//! reaches a function other than through a call (a field, a static, a closure
//! kept for later), a name that a pattern binds again in the function of its
//! `let` (`|dir|`, `for dir in …`), and a path a process started by the test
//! reads.

use std::collections::HashMap;

pub use turborepo_trace_core::names::HOLE;
use turborepo_trace_core::names::{
    Anchored, Collector, EVERYTHING_BELOW, MAX_STRING, MAX_UPS, Names, separates, ups_of, words,
};

use crate::lexer::{Tok, TokKind, tokenize};

/// Macros whose direct string arguments are a message.
const MESSAGE_MACROS: &[&str] = &[
    "panic",
    "unreachable",
    "todo",
    "unimplemented",
    "print",
    "println",
    "eprint",
    "eprintln",
    "trace",
    "debug",
    "info",
    "warn",
    "error",
    "bail",
    "anyhow",
];

/// Methods whose direct string argument is a message.
const MESSAGE_METHODS: &[&str] = &["expect", "expect_err", "context", "wrap_err"];

/// Macros whose direct string arguments are references or variable names the
/// extractor reads.
const REFERENCE_MACROS: &[&str] = &[
    "include",
    "include_str",
    "include_bytes",
    "env",
    "option_env",
    "cfg",
    "compile_error",
];

/// Attributes whose strings are no value of the program.
const SILENT_ATTRIBUTES: &[&str] = &[
    "doc",
    "cfg",
    "deprecated",
    "allow",
    "warn",
    "deny",
    "forbid",
    "expect",
    "must_use",
    "ignore",
    "should_panic",
    "error",
];

/// Functions that take pieces of a path, by name, on any receiver.
const PATH_FNS: &[&str] = &[
    "join",
    "join_component",
    "join_components",
    "join_unix_path",
    "push",
    "with_file_name",
    "set_file_name",
    "read",
    "read_to_string",
    "read_dir",
    "read_link",
    "open",
    "metadata",
    "symlink_metadata",
    "canonicalize",
    "copy",
    "rename",
];

/// Functions that join a segment onto a path: a chain of them with literal
/// arguments is one literal.
const JOIN_FNS: &[&str] = &["join", "join_component", "join_unix_path"];

/// Methods that leave the path they are called on as it is.
const SAME_PATH: &[&str] = &[
    "unwrap",
    "expect",
    "unwrap_or_default",
    "to_path_buf",
    "to_owned",
    "to_string",
    "to_str",
    "to_string_lossy",
    "to_os_string",
    "into_owned",
    "into_os_string",
    "into",
    "clone",
    "as_path",
    "as_ref",
    "as_str",
    "as_os_str",
    "borrow",
    "display",
    "canonicalize",
];

/// What a function that only spells the crate's location calls
/// ([`Scan::only_the_location`]): the variable, and conversions of what it
/// holds.
const LOCATION_ONLY: &[&str] = &[
    "std",
    "env",
    "var",
    "var_os",
    "path",
    "ffi",
    "Path",
    "PathBuf",
    "String",
    "OsString",
    "new",
    "from",
    "into",
    "map",
    "map_err",
    "ok",
    "unwrap",
    "unwrap_or",
    "unwrap_or_else",
    "to_path_buf",
    "to_owned",
    "to_string",
    "Ok",
    "Err",
    "Some",
];

/// Methods that hold a string against other text without making a path of it.
const TEXT_TESTS: &[&str] = &[
    "starts_with",
    "ends_with",
    "strip_prefix",
    "strip_suffix",
    "trim_start_matches",
    "trim_end_matches",
    "contains",
    "eq",
    "ne",
];

/// Passes over local assignments before every call is taken to hand the
/// path on ([`Scan::hands_on`]).
const HANDED_LOOKS: u8 = 3;

/// Words that are no name of a value.
const NO_VALUES: &[&str] = &[
    "as", "async", "await", "break", "const", "continue", "crate", "dyn", "else", "false", "fn",
    "for", "if", "impl", "in", "let", "loop", "match", "move", "mut", "pub", "ref", "return",
    "static", "super", "true", "unsafe", "use", "where", "while", "bool", "char", "str", "u8",
    "u16", "u32", "u64", "u128", "usize", "i8", "i16", "i32", "i64", "i128", "isize", "f32", "f64",
];

/// What marks a file with tests ([`has_tests`]).
const TEST_MARKERS: &[&[u8]] = &[
    b"#[test]",
    b"cfg(test)",
    b"::test]",
    b"::test(",
    b"#[test_case",
    b"#[rstest",
    b"proptest!",
];

/// A change confined to the body of a final, top-level `#[cfg(test)] mod`.
/// Compare the exact production bytes, not just tokens: doc comments, macro
/// inputs and line numbers outside the module can all be observable.
pub fn only_test_module_changed(before: &str, after: &str) -> bool {
    fn prefix(text: &str) -> Option<&str> {
        if !text.contains("#[cfg(test)]") || !text.trim_end().ends_with('}') {
            return None;
        }
        let src = text.as_bytes();
        let (mut tokens, mut issues) = (Vec::new(), Vec::new());
        tokenize(src, &mut tokens, &mut issues);
        if !issues.is_empty() {
            return None;
        }
        let mut stack = Vec::new();
        let mut last_open = None;
        for (i, t) in tokens.iter().enumerate() {
            match t.kind {
                TokKind::Punct(b'(') => stack.push(b')'),
                TokKind::Punct(b'[') => stack.push(b']'),
                TokKind::Punct(b'{') => {
                    if stack.is_empty() {
                        last_open = Some(i);
                    }
                    stack.push(b'}');
                }
                TokKind::Punct(b @ (b')' | b']' | b'}')) => {
                    if stack.pop()? != b {
                        return None;
                    }
                    if stack.is_empty() && i + 1 != tokens.len() {
                        last_open = None;
                    }
                }
                _ => {}
            }
        }
        let open = last_open?;
        // Seven tokens for `#[cfg(test)]`, then `mod` and the module name.
        let attr = open.checked_sub(7 + 2)?;
        if !stack.is_empty()
            || !tokens[open - 2].is_ident(src, "mod")
            || tokens[open - 1].kind != TokKind::Ident
            || text
                .get(tokens[attr].start as usize..tokens[open - 2].start as usize)?
                .trim_end()
                != "#[cfg(test)]"
            || (attr > 0 && !matches!(tokens[attr - 1].kind, TokKind::Punct(b';' | b'}')))
        {
            return None;
        }
        text.get(..tokens[open].end as usize)
    }
    prefix(after).is_some_and(|head| prefix(before) == Some(head))
}

/// Whether the Rust file `src` has tests in it: a `#[test]` of any harness, or
/// code that is only compiled for tests.
pub fn has_tests(src: &[u8]) -> bool {
    TEST_MARKERS
        .iter()
        .any(|m| memchr::memmem::find(src, m).is_some())
}

/// The names of the Rust file `src` (`turborepo_trace_core::names`), of all its
/// code. `test_file`: the file has tests, or is one (see the module
/// documentation).
pub fn names(src: &[u8], test_file: bool) -> Names {
    let mut toks = Vec::new();
    let mut issues = Vec::new();
    tokenize(src, &mut toks, &mut issues);
    let scan = Scan::new(src, &toks);
    let parts = scan.parts();
    scan.names_where(&parts, &|_| true, test_file)
}

/// The names of the Rust file `src` by the builds that have the code: those of
/// the code every build of the crate has, and those of the code only the
/// crate's own tests have (see "Code that only the tests have" in the module
/// documentation). `test_file`: the file is below `tests/` or `benches/`: all
/// of it is a test.
pub fn names_by_build(src: &[u8], test_file: bool) -> (Names, Names) {
    let mut toks = Vec::new();
    let mut issues = Vec::new();
    tokenize(src, &mut toks, &mut issues);
    names_by_build_of(src, &toks, test_file)
}

/// As [`names_by_build`], for a file that is tokenized already.
pub(crate) fn names_by_build_of(src: &[u8], toks: &[Tok], test_file: bool) -> (Names, Names) {
    let scan = Scan::new(src, toks);
    let parts = scan.parts();
    let tests = scan.test_only(test_file);
    let in_tests = |k: usize| tests.get(k).copied().unwrap_or(false);
    (
        scan.names_where(&parts, &|k| !in_tests(k), false),
        scan.names_where(&parts, &in_tests, test_file || has_tests(src)),
    )
}

/// What a file holds: its strings, parent steps and working-directory uses,
/// and where its crate's location goes.
struct Parts {
    found: Found,
    followed: Followed,
}

/// One string literal that can hold a name.
struct Literal {
    value: String,
    path_arg: bool,
    line: u32,
    at: u32,
    /// The token of the (last) string and the opening token of its group.
    tok: usize,
    group: usize,
    /// The literal is the only argument of a joining function.
    joined: bool,
}

#[derive(Default)]
struct Found {
    literals: Vec<Literal>,
    /// The parent steps that are not part of a followed path, by token, in
    /// order: the `..` segments of a string, `.parent()`, `.pop()`,
    /// `ParentDir`.
    steps: Vec<(usize, u32)>,
    /// The uses of the working directory: the token and its line.
    cwd: Vec<(usize, u32)>,
}

impl Found {
    /// The parent steps between the tokens `from` and `to`.
    fn steps_in(&self, from: usize, to: usize) -> u32 {
        self.steps
            .iter()
            .filter(|(at, _)| from <= *at && *at <= to)
            .fold(0u32, |sum, (_, n)| sum.saturating_add(*n))
            .min(MAX_UPS)
    }
}

/// A use of the crate's location: the token it starts at, and the directory
/// the path has (relative to the crate's) where it leaves what is followed.
struct Use {
    tok: usize,
    rel: String,
}

/// Maximum nesting of `(…)`, `concat!(…)` and path constructors in
/// [`Scan::path`]: matches the expression evaluator in `extract.rs`. Deeper
/// expressions are not descended further and conservatively overflow the
/// file's names.
const MAX_PATH_DEPTH: usize = 16;

/// Where the crate's location goes, and the tokens that are part of a followed
/// path (their parent steps and strings are the path's, not the file's).
struct Followed {
    uses: Vec<Use>,
    used: Vec<bool>,
    /// The first token of every followed path, also of those that something
    /// followed holds, in the order of the file.
    sites: Vec<usize>,
    functions: Vec<Function>,
    /// `None`: the file does not use its location.
    modules: Option<Modules>,
    /// Tokens where [`Scan::path`] exhausted [`MAX_PATH_DEPTH`].
    overflow: Vec<usize>,
}

/// What [`Scan::path`] found at a token.
enum PathMatch {
    /// No followed path starts here.
    None,
    /// A followed path: its directory relative to the crate, whether every
    /// part was followed, and the token after it.
    Path(String, bool, usize),
    /// Nesting exceeded [`MAX_PATH_DEPTH`].
    Overflow,
}

/// An enclosing wrapper pushed while [`Scan::path`] descends iteratively.
enum PathFrame {
    /// `(…)`, `Path::new(…)`, `PathBuf::from(…)`, `String::from(…)`,
    /// `OsStr::new(…)`, `OsString::from(…)`: opened at `open`.
    Group(usize),
    /// `concat!(…)`: opened at `open`.
    Concat(usize),
}

/// The module of a token that is in no inline module: the file.
const FILE: u32 = u32::MAX;

/// How many tokens of a function are looked at for the uses of a `let`.
const NEAR: usize = 1 << 14;

/// The inline modules of a file (`mod name { … }`).
struct Modules {
    /// The tokens that open and close each.
    ranges: Vec<(usize, usize)>,
    /// The innermost module of each token ([`FILE`]: none).
    of: Vec<u32>,
    /// Whether the module, or a module in it, declares a child in another file
    /// (`mod name;`).
    children_elsewhere: Vec<bool>,
    file_children_elsewhere: bool,
}

impl Modules {
    /// The tokens of the module, or of the file.
    fn range(&self, module: u32) -> (usize, usize) {
        self.ranges
            .get(module as usize)
            .copied()
            .unwrap_or((0, self.of.len().saturating_sub(1)))
    }

    fn has_children_elsewhere(&self, module: u32) -> bool {
        self.children_elsewhere
            .get(module as usize)
            .copied()
            .unwrap_or(self.file_children_elsewhere)
    }
}

/// A function with a body.
struct Function {
    name: String,
    /// The `fn` keyword, the `(` of the parameters, the `{` and the `}` of the
    /// body.
    at: usize,
    parameters: usize,
    open: usize,
    close: usize,
    /// `fn name()`.
    no_parameters: bool,
    /// It has a return type.
    returns: bool,
}

/// The names that hold a followed path, with the path.
#[derive(Default)]
struct Bindings {
    /// `const` and `static` items.
    items: HashMap<String, String>,
    /// `let` bindings, with the end of the function they are in.
    locals: Vec<(String, String, usize)>,
    /// Functions without parameters whose body is a followed path.
    returns: HashMap<String, String>,
}

impl Bindings {
    fn get(&self, name: &str) -> Option<&String> {
        self.locals
            .iter()
            .rev()
            .find(|l| l.0 == name)
            .map(|l| &l.1)
            .or_else(|| self.items.get(name))
    }
}

/// What a string directly inside a group is.
#[derive(Copy, Clone, PartialEq, Eq)]
enum Role {
    /// A string like any other.
    Plain,
    /// An argument of a path function.
    Path,
    /// A message, a reference or an attribute without values: no name.
    Silent,
}

struct Group {
    open: usize,
    role: Role,
    /// A macro call: `{…}` in its strings are placeholders.
    in_macro: bool,
    /// An attribute, or a group inside one.
    in_attribute: bool,
}

struct Scan<'a> {
    src: &'a [u8],
    toks: &'a [Tok],
    /// Offsets of the line breaks.
    lines: Vec<u32>,
}

impl<'a> Scan<'a> {
    fn new(src: &'a [u8], toks: &'a [Tok]) -> Self {
        Scan {
            src,
            toks,
            lines: memchr::memchr_iter(b'\n', src).map(|i| i as u32).collect(),
        }
    }

    fn parts(&self) -> Parts {
        let followed = self.follow();
        let found = self.strings(&followed.used);
        Parts { found, followed }
    }

    /// The names of the tokens that `has` holds for. `tests`: the code has
    /// tests, which run in the package directory.
    fn names_where(&self, parts: &Parts, has: &dyn Fn(usize) -> bool, tests: bool) -> Names {
        let mut c = Collector::new();
        for l in parts.found.literals.iter().filter(|l| has(l.tok)) {
            if l.value.len() > MAX_STRING {
                continue;
            }
            let whole = !l.value.chars().any(separates);
            c.at = Some(l.at);
            for w in words(&l.value) {
                c.word(w, l.path_arg && whole, l.line);
            }
        }
        let mut names = c.finish();
        // Every parent step of the file, in whatever build: it can only name more.
        names.ups = parts.found.steps_in(0, self.toks.len());
        names.anchored = self.entries(&parts.followed, &parts.found, has);
        names.cwd = parts
            .found
            .cwd
            .iter()
            .find(|(at, _)| has(*at))
            .map(|(_, line)| *line)
            .or_else(|| tests.then_some(1));
        names.overflow |= parts.followed.overflow.iter().any(|&at| has(at));
        names
    }

    /// The tokens of the code that only the crate's own tests have: an item
    /// with `#[cfg(test)]` or `#[cfg(all(test, …))]`, a function with `#[test]`
    /// (of any harness), `#[test_case]`, `#[rstest]` or `#[bench]`, and all of
    /// a file with `#![cfg(test)]`. `all`: the file is a test (below
    /// `tests/`).
    fn test_only(&self, all: bool) -> Vec<bool> {
        let n = self.toks.len();
        let cfg_test = |open: usize| {
            self.ident(open + 1) == Some("cfg")
                && self.punct(open + 2, b'(')
                && ((self.ident(open + 3) == Some("test") && self.punct(open + 4, b')'))
                    || (self.ident(open + 3) == Some("all")
                        && self.punct(open + 4, b'(')
                        && self.ident(open + 5) == Some("test")))
        };
        // `#![cfg(test)]` at file level covers the crate root. The same attribute
        // inside `mod name { ... }` covers that module only.
        let mut opens: Vec<usize> = Vec::new();
        let mut file_level = all;
        let mut module_ranges: Vec<(usize, usize)> = Vec::new();
        if !all {
            for i in 0..n {
                match self.toks[i].kind {
                    TokKind::Punct(b'{') => opens.push(i),
                    TokKind::Punct(b'}') => {
                        opens.pop();
                    }
                    TokKind::Punct(b'#')
                        if self.punct(i + 1, b'!')
                            && self.punct(i + 2, b'[')
                            && cfg_test(i + 2) =>
                    {
                        match opens.last().copied() {
                            None => file_level = true,
                            Some(open) if self.brace_is_module(open) => {
                                module_ranges.push((open, self.matching(open)));
                            }
                            Some(_) => {}
                        }
                    }
                    _ => {}
                }
            }
        }
        let mut out = vec![file_level; n];
        if file_level {
            return out;
        }
        for (open, end) in module_ranges {
            for slot in out.iter_mut().take(end.saturating_add(1)).skip(open) {
                *slot = true;
            }
        }
        let mut i = 0;
        while i < n {
            if !(self.punct(i, b'#') && self.punct(i + 1, b'[')) {
                i += 1;
                continue;
            }
            let open = i + 1;
            let close = self.matching(open);
            // The last segment of the attribute's path: `test` of `tokio::test`.
            let mut last = open + 1;
            while self.punct(last + 1, b':') && self.punct(last + 2, b':') {
                last += 3;
            }
            let tests = cfg_test(open)
                || (matches!(
                    self.ident(last),
                    Some("test" | "test_case" | "rstest" | "bench")
                ) && (last + 1 == close || self.punct(last + 1, b'(')));
            if !tests {
                i = close + 1;
                continue;
            }
            // The item: behind its other attributes, up to the `}` of its body or
            // its `;`.
            let mut at = close + 1;
            let mut end = n.saturating_sub(1);
            while at < n {
                match self.toks[at].kind {
                    TokKind::Punct(b'(' | b'[') => at = self.matching(at),
                    TokKind::Punct(b'{') => {
                        end = self.matching(at);
                        break;
                    }
                    TokKind::Punct(b';') => {
                        end = at;
                        break;
                    }
                    _ => {}
                }
                at += 1;
            }
            for t in out.iter_mut().take(end + 1).skip(i) {
                *t = true;
            }
            i = end + 1;
        }
        out
    }

    /// Whether `{` at `open` is the body of a `mod` item, not a function or
    /// block.
    fn brace_is_module(&self, open: usize) -> bool {
        let mut k = open;
        let mut steps = 0usize;
        while k > 0 && steps < 8 {
            k -= 1;
            steps += 1;
            if self.ident(k) == Some("mod") {
                return true;
            }
            if matches!(self.toks[k].kind, TokKind::Punct(b';' | b'}' | b'{')) {
                return false;
            }
        }
        false
    }

    fn line(&self, at: u32) -> u32 {
        self.lines.partition_point(|&nl| nl < at) as u32 + 1
    }

    fn punct(&self, i: usize, b: u8) -> bool {
        self.toks.get(i).is_some_and(|t| t.is_punct(b))
    }

    fn ident(&self, i: usize) -> Option<&str> {
        let t = self.toks.get(i)?;
        matches!(t.kind, TokKind::Ident | TokKind::RawIdent)
            .then(|| std::str::from_utf8(t.bytes(self.src)).ok())
            .flatten()
    }

    fn is_str(&self, i: usize) -> bool {
        self.toks
            .get(i)
            .is_some_and(|t| matches!(t.kind, TokKind::Str(_)))
    }

    fn text(&self, i: usize) -> Option<String> {
        self.toks
            .get(i)
            .and_then(|t| t.text(self.src))
            .map(|s| s.into_owned())
    }

    /// The token that closes the group opened at `open`, or the last token.
    fn matching(&self, open: usize) -> usize {
        let mut depth = 0usize;
        for (i, t) in self.toks.iter().enumerate().skip(open) {
            match t.kind {
                TokKind::Punct(b'(' | b'[' | b'{') => depth += 1,
                TokKind::Punct(b')' | b']' | b'}') => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        return i;
                    }
                }
                _ => {}
            }
        }
        self.toks.len().saturating_sub(1)
    }

    /// Whether the token before `i` makes `i` a segment of a longer path or a
    /// member (`a::b`, `a.b`).
    fn qualified(&self, i: usize) -> bool {
        i > 0 && (self.punct(i - 1, b':') || self.punct(i - 1, b'.'))
    }

    /// The callee of the group opened at `open`: its name, whether it is a
    /// macro, and the segment before the name (`Path` in `Path::new`).
    fn callee(&self, open: usize) -> Option<(&str, bool, Option<&str>)> {
        let mut at = open.checked_sub(1)?;
        let is_macro = self.punct(at, b'!');
        if is_macro {
            at = at.checked_sub(1)?;
        }
        let name = self.ident(at)?;
        let qualifier = (at >= 3 && self.punct(at - 1, b':') && self.punct(at - 2, b':'))
            .then(|| self.ident(at - 3))
            .flatten();
        Some((name, is_macro, qualifier))
    }

    /// What a string directly inside the group opened at `open` is; `outer`:
    /// the group around it.
    fn group(&self, open: usize, outer: Option<&Group>) -> Group {
        let plain = Group {
            open,
            role: Role::Plain,
            in_macro: false,
            in_attribute: outer.is_some_and(|g| g.in_attribute),
        };
        let Some(b) = self.toks.get(open) else {
            return plain;
        };
        // An attribute: `#[…]`, `#![…]`.
        if b.is_punct(b'[')
            && open > 0
            && (self.punct(open - 1, b'#')
                || (self.punct(open - 1, b'!') && open > 1 && self.punct(open - 2, b'#')))
        {
            let silent = self
                .ident(open + 1)
                .is_some_and(|name| SILENT_ATTRIBUTES.contains(&name));
            return Group {
                role: if silent { Role::Silent } else { Role::Plain },
                in_attribute: true,
                ..plain
            };
        }
        // Everything inside a silent attribute is silent. A message is silent
        // only in its direct arguments: `panic!("{}", read("a/b.txt"))`.
        if outer.is_some_and(|g| g.role == Role::Silent && g.in_attribute) {
            return Group {
                role: Role::Silent,
                ..plain
            };
        }
        match self.callee(open) {
            Some((name, true, _)) => Group {
                role: if MESSAGE_MACROS.contains(&name) || REFERENCE_MACROS.contains(&name) {
                    Role::Silent
                } else {
                    Role::Plain
                },
                in_macro: true,
                ..plain
            },
            Some((name, false, qualifier)) if b.is_punct(b'(') => {
                let path = PATH_FNS.contains(&name)
                    || (matches!(name, "new" | "from")
                        && qualifier.is_some_and(|q| q.contains("Path")));
                Group {
                    role: if path {
                        Role::Path
                    } else if MESSAGE_METHODS.contains(&name) {
                        Role::Silent
                    } else {
                        Role::Plain
                    },
                    ..plain
                }
            }
            // A list of segments handed to a joining path function:
            // `join_components(&["a", "b"])`.
            _ if b.is_punct(b'[')
                && outer.is_some_and(|g| {
                    g.role == Role::Path
                        && self.callee(g.open).is_some_and(|(name, is_macro, _)| {
                            !is_macro && (JOIN_FNS.contains(&name) || name == "join_components")
                        })
                }) =>
            {
                Group {
                    role: Role::Path,
                    ..plain
                }
            }
            _ => plain,
        }
    }

    /// The strings, parent steps and working-directory uses of the file.
    /// `used`: tokens of followed paths.
    fn strings(&self, used: &[bool]) -> Found {
        let mut out = Found::default();
        let mut groups: Vec<Group> = Vec::new();
        for (i, t) in self.toks.iter().enumerate() {
            match t.kind {
                TokKind::Punct(b'(' | b'[' | b'{') => {
                    let g = self.group(i, groups.last());
                    groups.push(g);
                }
                TokKind::Punct(b')' | b']' | b'}') => {
                    groups.pop();
                }
                TokKind::Ident if !used.get(i).copied().unwrap_or(false) => {
                    let name = self.ident(i).unwrap_or_default();
                    // `p.parent()` (the methods of a path take no argument), and the
                    // function itself: `.and_then(Path::parent)`.
                    let called = (i > 0
                        && self.punct(i - 1, b'.')
                        && self.punct(i + 1, b'(')
                        && self.punct(i + 2, b')'))
                        || (i > 1 && self.punct(i - 1, b':') && self.punct(i - 2, b':'));
                    match name {
                        // `std::env::current_dir()`. Not the method that sets the
                        // directory of a process that is started:
                        // `command.current_dir(dir)`.
                        "current_dir"
                            if !(i > 0
                                && self.punct(i - 1, b'.')
                                && self.punct(i + 1, b'(')
                                && !self.punct(i + 2, b')')) =>
                        {
                            out.cwd.push((i, self.line(t.start)))
                        }
                        "parent" if called && !self.repeated_parent(i) => out.steps.push((i, 1)),
                        "pop" if called && !self.pops_a_collection(i) => out.steps.push((i, 1)),
                        "ancestors" if called => out.steps.push((i, MAX_UPS)),
                        "ParentDir" => out.steps.push((i, 1)),
                        _ => {}
                    }
                }
                TokKind::Str(_) => {
                    let group = groups.last();
                    if group.is_some_and(|g| g.role == Role::Silent)
                        || used.get(i).copied().unwrap_or(false)
                    {
                        continue;
                    }
                    let Some(text) = t.text(self.src) else {
                        continue;
                    };
                    let value = if group.is_some_and(|g| g.in_macro) {
                        placeholders_to_holes(&text)
                    } else {
                        text.into_owned()
                    };
                    // The working directory itself, unless the string is only held
                    // against other text (`name.starts_with("./")`) or is a segment.
                    if matches!(value.as_str(), "." | "./")
                        && !self.compared(i)
                        && !group.is_some_and(|g| {
                            // Joined onto a path it adds nothing: `dir.join(".")`.
                            self.callee(g.open).is_some_and(|(name, _, _)| {
                                TEXT_TESTS.contains(&name)
                                    || JOIN_FNS.contains(&name)
                                    || name == "push"
                            })
                        })
                    {
                        out.cwd.push((i, self.line(t.start)));
                    }
                    // A string that is only compared builds no path: `".." => …`.
                    let text_test = group.is_some_and(|g| {
                        g.open >= 2
                            && self.punct(g.open - 2, b'.')
                            && self.only_argument(i, g.open)
                            && self
                                .ident(g.open - 1)
                                .is_some_and(|name| TEXT_TESTS.contains(&name))
                    });
                    if value.len() <= MAX_STRING && !self.compared(i) && !text_test {
                        let steps: u32 = words(&value).map(ups_of).sum();
                        if steps > 0 {
                            out.steps.push((i, steps));
                        }
                    }
                    let path_arg = group.is_some_and(|g| g.role == Role::Path);
                    let open = group.map_or(usize::MAX, |g| g.open);
                    if path_arg && self.continues(out.literals.last(), i, open) {
                        if let Some(last) = out.literals.last_mut() {
                            if !last.value.ends_with('/') {
                                last.value.push('/');
                            }
                            last.value.push_str(&value);
                            last.tok = i;
                            last.group = open;
                        }
                        continue;
                    }
                    out.literals.push(Literal {
                        value,
                        path_arg,
                        line: self.line(t.start),
                        at: t.start,
                        tok: i,
                        group: open,
                        joined: path_arg
                            && self.only_argument(i, open)
                            && self.callee(open).is_some_and(|(name, _, _)| {
                                JOIN_FNS.contains(&name) || matches!(name, "new" | "from")
                            }),
                    });
                }
                _ => {}
            }
        }
        out
    }

    /// Whether the string at `i` is a pattern or an operand of a comparison:
    /// `".." =>`, `"." | ".."`, `== ".."`, `!= ".."`.
    fn compared(&self, i: usize) -> bool {
        let equals =
            |k: usize| self.punct(k + 1, b'=') && (self.punct(k, b'=') || self.punct(k, b'!'));
        (self.punct(i + 1, b'=') && self.punct(i + 2, b'>'))
            || self.punct(i + 1, b'|')
            || (i > 0 && self.punct(i - 1, b'|'))
            || equals(i + 1)
            || (i > 1 && equals(i - 2))
    }

    /// `p.parent()` borrows `p`. Reading the same parent twice in one
    /// iteration over `&paths` cannot move the item two directories up.
    /// Only recognize a plain shared iteration binding. Stop at a scope
    /// boundary or a possible rebinding; chained calls still count separately.
    fn repeated_parent(&self, i: usize) -> bool {
        // `field: p.parent()` has a bare receiver; `obj.p` and `mod::p` do not.
        let bare = |k: usize| {
            k > 0
                && !self.punct(k - 1, b'.')
                && !(k > 1 && self.punct(k - 1, b':') && self.punct(k - 2, b':'))
        };
        if i < 3 || !self.punct(i - 1, b'.') || !bare(i - 2) {
            return false;
        }
        let Some(item) = self.ident(i - 2) else {
            return false;
        };
        let mut previous = false;
        let mut binding = false;
        let mut closed = 0;
        // Bound the lookback just as for collection pops. Missing a repeat
        // only widens the directory.
        for k in (i.saturating_sub(256)..i - 2).rev() {
            if self.punct(k, b'}') {
                closed += 1;
            }
            if closed > 0 {
                // A closed group may be a destructuring pattern, not a block.
                if self.ident(k) == Some(item) {
                    return false;
                }
                if self.punct(k, b'{') {
                    closed -= 1;
                }
                continue;
            }
            if self.punct(k, b'!')
                || self.punct(k, b'|')
                || matches!(self.ident(k), Some("fn" | "for" | "match"))
            {
                return false;
            }
            if self.punct(k, b'{')
                && k >= 5
                && self.ident(k - 5) == Some("for")
                && self.ident(k - 4) == Some(item)
                && self.ident(k - 3) == Some("in")
                && self.punct(k - 2, b'&')
                && self.ident(k - 1).is_some()
            {
                return previous;
            }
            if self.punct(k, b'=') {
                binding = true;
            }
            if self.punct(k, b';') {
                binding = false;
            }
            if self.ident(k) == Some(item) {
                if binding || self.declared(k) {
                    return false;
                }
                previous |= bare(k)
                    && self.punct(k + 1, b'.')
                    && self.ident(k + 2) == Some("parent")
                    && self.punct(k + 3, b'(')
                    && self.punct(k + 4, b')');
            }
        }
        false
    }

    /// Whether the `.pop()` at token `i` is called on a name that the code
    /// before it declares as a collection or a string (`let mut queue =
    /// vec![…]`, `stack: Vec<Frame>`): no step of a path. A receiver that is
    /// not a plain name, or one whose declaration says nothing, can be a path.
    fn pops_a_collection(&self, i: usize) -> bool {
        const COLLECTIONS: &[&str] = &[
            "Vec",
            "vec",
            "VecDeque",
            "BinaryHeap",
            "String",
            "HashMap",
            "BTreeMap",
            "HashSet",
            "BTreeSet",
            "SmallVec",
        ];
        let Some(receiver) = i.checked_sub(2) else {
            return false;
        };
        let Some(name) = self.ident(receiver) else {
            return false;
        };
        if self.qualified(receiver) {
            return false;
        }
        // The nearest declaration before the call: `let [mut] name …;`, `name: T`.
        let from = receiver.saturating_sub(2000);
        let Some(declared) = (from..receiver).rev().find(|&k| {
            self.ident(k) == Some(name)
                && !self.qualified(k)
                && (self.declared(k) || (self.punct(k + 1, b':') && !self.punct(k + 2, b':')))
        }) else {
            return false;
        };
        (declared + 1..(declared + 48).min(receiver))
            .take_while(|&k| !self.punct(k, b';') && !self.punct(k, b'{'))
            .any(|k| self.ident(k).is_some_and(|w| COLLECTIONS.contains(&w)))
    }

    /// Whether the string at `i` is the only argument of the group opened at
    /// `open`.
    fn only_argument(&self, i: usize, open: usize) -> bool {
        open.checked_add(1) == Some(i) && self.punct(i + 1, b')')
    }

    /// Whether the path argument at `i` (in the group opened at `open`) goes on
    /// where the literal `last` ends: the next literal argument of a joining
    /// call or its segment list (`join("a", "b")`, `join_components(&["a",
    /// "b"])`), or the literal argument of a join called on the result of a
    /// join (`.join("a").join("b")`). Multi-path functions such as `copy(from,
    /// to)` and `rename(from, to)` take independent paths and are not joined.
    fn continues(&self, last: Option<&Literal>, i: usize, open: usize) -> bool {
        let Some(last) = last else {
            return false;
        };
        if !last.path_arg || self.text(i).is_none_or(|v| v.starts_with('/')) {
            return false;
        }
        if last.group == open {
            let joins = self.punct(open, b'[')
                || self.callee(open).is_some_and(|(name, is_macro, _)| {
                    !is_macro && (JOIN_FNS.contains(&name) || name == "join_components")
                });
            // Only separators between the two.
            return joins && (last.tok + 1..i).all(|k| self.punct(k, b',') || self.punct(k, b'&'));
        }
        // `"a") . join ( "b"`.
        last.joined
            && self.only_argument(i, open)
            && open == last.tok + 4
            && self.punct(last.tok + 2, b'.')
            && self
                .ident(last.tok + 3)
                .is_some_and(|name| JOIN_FNS.contains(&name))
    }

    // ---- the crate's location ----

    /// The inline modules of the file (`mod name { … }`), which of them each
    /// token is in, and which declare a child in another file.
    fn modules(&self) -> Modules {
        let n = self.toks.len();
        let mut out = Modules {
            ranges: Vec::new(),
            of: vec![FILE; n],
            children_elsewhere: Vec::new(),
            file_children_elsewhere: false,
        };
        // The modules around the token, innermost last.
        let mut around: Vec<u32> = Vec::new();
        for i in 0..n {
            while let Some(&m) = around.last()
                && out.ranges[m as usize].1 < i
            {
                around.pop();
            }
            if self.punct(i, b'{')
                && i >= 2
                && self.ident(i - 1).is_some()
                && self.ident(i - 2) == Some("mod")
            {
                around.push(out.ranges.len() as u32);
                out.ranges.push((i, self.matching(i)));
                out.children_elsewhere.push(false);
            }
            out.of[i] = around.last().copied().unwrap_or(FILE);
            // `mod name;`: a child in a file of its own, of every module around.
            if self.ident(i) == Some("mod")
                && self.ident(i + 1).is_some()
                && self.punct(i + 2, b';')
            {
                out.file_children_elsewhere = true;
                for &m in &around {
                    out.children_elsewhere[m as usize] = true;
                }
            }
        }
        out
    }

    /// The functions of the file that have a body, in the order of the file.
    fn functions(&self) -> Vec<Function> {
        let mut out = Vec::new();
        for i in 0..self.toks.len() {
            if self.ident(i) != Some("fn") {
                continue;
            }
            let Some(name) = self.ident(i + 1) else {
                continue;
            };
            // The parameters, after the generics.
            let limit = (i + 66).min(self.toks.len());
            let Some(parameters) = (i + 2..limit)
                .take_while(|&k| !self.punct(k, b'{') && !self.punct(k, b';'))
                .find(|&k| self.punct(k, b'('))
            else {
                continue;
            };
            let end = self.matching(parameters);
            // The body, after the return type and the bounds.
            let mut depth = 0usize;
            let mut open = None;
            let returns = self.punct(end + 1, b'-') && self.punct(end + 2, b'>');
            for k in end + 1..(end + 257).min(self.toks.len()) {
                match self.toks[k].kind {
                    TokKind::Punct(b'(' | b'[') => depth += 1,
                    TokKind::Punct(b')' | b']') => depth = depth.saturating_sub(1),
                    TokKind::Punct(b'{') if depth == 0 => {
                        open = Some(k);
                        break;
                    }
                    TokKind::Punct(b';' | b'}') if depth == 0 => break,
                    _ => {}
                }
            }
            if let Some(open) = open {
                out.push(Function {
                    name: name.to_owned(),
                    at: i,
                    parameters,
                    open,
                    close: self.matching(open),
                    no_parameters: end == parameters + 1,
                    returns,
                });
            }
        }
        out
    }

    /// Follows every use of the crate's location.
    fn follow(&self) -> Followed {
        let mut out = Followed {
            uses: Vec::new(),
            used: vec![false; self.toks.len()],
            sites: Vec::new(),
            functions: Vec::new(),
            modules: None,
            overflow: Vec::new(),
        };
        if !ANCHORS
            .iter()
            .any(|a| memchr::memmem::find(self.src, a).is_some())
        {
            return out;
        }
        let functions = self.functions();
        let modules = self.modules();
        let mut cx = Bindings::default();
        // The items that hold a path, wherever they are declared: an item can be used
        // above its declaration.
        for i in 0..self.toks.len() {
            if matches!(self.ident(i), Some("const" | "static"))
                && let Some((name, start)) = self.binding(i)
            {
                match self.path(start, &cx, &mut Vec::new()) {
                    PathMatch::Path(rel, true, end) if self.punct(end, b';') => {
                        cx.items.insert(name, rel);
                    }
                    PathMatch::Overflow => out.overflow.push(start),
                    _ => {}
                }
            }
        }
        // The functions that return a path: `fn fixtures() -> PathBuf { … }`. A call
        // without a receiver is one of a function without `self`, so a method of the
        // same name is another thing; two such functions of one name are not told
        // apart. One can call another, so until nothing is added.
        let mut named: HashMap<&str, u32> = HashMap::new();
        for f in functions.iter().filter(|f| f.no_parameters) {
            *named.entry(f.name.as_str()).or_default() += 1;
        }
        let candidates: Vec<&Function> = functions
            .iter()
            .filter(|f| f.no_parameters && named.get(f.name.as_str()) == Some(&1))
            .collect();
        // The functions that choose between two spellings of the location: the
        // variable as cargo sets it for the test, else as it was for the build.
        let mut spelled: HashMap<usize, &Function> = HashMap::new();
        for f in &candidates {
            if f.returns && !cx.returns.contains_key(&f.name) && self.only_the_location(f) {
                cx.returns.insert(f.name.clone(), String::new());
                spelled.insert(f.close, f);
            }
        }
        for _ in 0..4 {
            let mut added = false;
            for f in &candidates {
                if !cx.returns.contains_key(&f.name) {
                    match self.path(f.open + 1, &cx, &mut Vec::new()) {
                        PathMatch::Path(rel, true, end) if end == f.close => {
                            cx.returns.insert(f.name.clone(), rel);
                            added = true;
                        }
                        PathMatch::Overflow => out.overflow.push(f.open + 1),
                        _ => {}
                    }
                }
            }
            if !added {
                break;
            }
        }
        // Where the names of those functions occur.
        let mut occurrences: HashMap<&str, Vec<usize>> = HashMap::new();
        if !cx.returns.is_empty() {
            for i in 0..self.toks.len() {
                if let Some((name, _)) = self.ident(i).and_then(|w| cx.returns.get_key_value(w)) {
                    occurrences.entry(name.as_str()).or_default().push(i);
                }
            }
        }
        let bodies: HashMap<usize, &Function> = functions.iter().map(|f| (f.open, f)).collect();
        // The ends of the functions around the token.
        let mut ends: Vec<usize> = Vec::new();
        let mut i = 0;
        while i < self.toks.len() {
            // Past the end of a function its `let`s hold nothing.
            while let Some(&end) = ends.last()
                && i > end
            {
                ends.pop();
                cx.locals.retain(|l| l.2 != end);
            }
            if let Some(f) = bodies.get(&i) {
                ends.push(f.close);
            }
            // `let [mut] NAME [: T] = …;`, `const NAME: T = …;`, `static NAME: T = …;`.
            let binding = self.binding(i);
            let local = binding.is_some() && self.ident(i) == Some("let");
            let around = ends.last().copied().unwrap_or(usize::MAX);
            let start = binding.as_ref().map_or(i, |b| b.1);
            if binding.is_none() && self.qualified(start) {
                i += 1;
                continue;
            }
            // A `let` of a name ends what the name held before.
            if local && let Some((name, _)) = &binding {
                cx.locals.retain(|l| !(l.0 == *name && l.2 == around));
            }
            // `name.pop();`, `name.push("literal");`: the path the name holds moves.
            if let Some(moved) = self.moved(i, &cx) {
                let (rel, argument, end) = moved;
                if let Some(l) = self
                    .ident(i)
                    .and_then(|name| cx.locals.iter_mut().rev().find(|l| l.0 == name))
                {
                    l.1 = rel;
                }
                for k in [Some(i + 2), argument].into_iter().flatten() {
                    if let Some(u) = out.used.get_mut(k) {
                        *u = true;
                    }
                }
                out.sites.push(i);
                i = end;
                continue;
            }
            let mut used = Vec::new();
            let (mut rel, exact, end) = match self.path(start, &cx, &mut used) {
                PathMatch::Path(rel, exact, end) => (rel, exact, end),
                PathMatch::Overflow => {
                    out.overflow.push(start);
                    i += 1;
                    continue;
                }
                PathMatch::None => {
                    i += 1;
                    continue;
                }
            };
            for k in used {
                if let Some(u) = out.used.get_mut(k) {
                    *u = true;
                }
            }
            out.sites.push(start);
            // The path leaves here, unless something that is followed holds it: a
            // `let`, whose later uses say where each of them leaves, or the body
            // of a function whose calls do.
            let mut leaves = true;
            if local
                && exact
                && self.punct(end, b';')
                && let Some((name, _)) = &binding
                // The rest of the function is looked at for the name: not of one
                // that is too long for that.
                && around.saturating_sub(end) <= NEAR
                && !self.assigned(name, end, around)
            {
                if self.popped_in_a_loop(name, end, around) {
                    // A search towards the root: it can be any directory above, and
                    // the name is not followed.
                    rel = join(&rel, &"../".repeat(MAX_UPS as usize));
                } else {
                    leaves = self.captured(name, end, around);
                    cx.locals.push((name.clone(), rel.clone(), around));
                }
            } else if let Some(f) = start.checked_sub(1).and_then(|open| bodies.get(&open))
                && exact
                && end == f.close
                && cx.returns.contains_key(&f.name)
            {
                leaves = !self.private(f, &modules, occurrences.get(f.name.as_str()));
            } else if let Some(f) = ends.last().and_then(|close| spelled.get(close)) {
                // Every use in the body is the same directory, and one entry is
                // kept for each: the first says it for a function others can call.
                leaves = !self.private(f, &modules, occurrences.get(f.name.as_str()));
            }
            if leaves {
                out.uses.push(Use { tok: start, rel });
            }
            i = end.max(i + 1);
        }
        drop(bodies);
        drop(occurrences);
        drop(spelled);
        drop(candidates);
        out.functions = functions;
        out.modules = Some(modules);
        out
    }

    /// Whether the body of `f` is the crate's location and nothing else, in
    /// more than one expression:
    ///
    /// ```ignore
    /// match std::env::var("CARGO_MANIFEST_DIR") {
    ///     Ok(dir) => PathBuf::from(dir),
    ///     Err(_) => PathBuf::from(env!("CARGO_MANIFEST_DIR")),
    /// }
    /// ```
    ///
    /// The body names the variable, and every other thing in it is one that
    /// cannot make another path of it: a string is the name of the variable,
    /// and what is called is a conversion ([`LOCATION_ONLY`]). The names it
    /// binds (`dir`) hold the location or an error.
    fn only_the_location(&self, f: &Function) -> bool {
        let mut located = false;
        for k in f.open + 1..f.close {
            match self.toks[k].kind {
                TokKind::Str(_) => {
                    if self.text(k).as_deref() != Some(MANIFEST_DIR) {
                        return false;
                    }
                    located = true;
                }
                TokKind::Ident => {
                    let Some(word) = self.ident(k) else {
                        return false;
                    };
                    // A name the body binds or reads is no call.
                    let called = self.punct(k + 1, b'(')
                        || self.punct(k + 1, b'!')
                        || (self.punct(k + 1, b':') && self.punct(k + 2, b':'))
                        || (k > 0 && self.punct(k - 1, b'.'));
                    if called && !LOCATION_ONLY.contains(&word) {
                        return false;
                    }
                }
                _ => {}
            }
        }
        located
    }

    /// `name.pop();` or `name.push("literal");` at token `i`, for a local that
    /// holds a followed path: the path after it, the token of the literal, and
    /// the token after the call.
    fn moved(&self, i: usize, cx: &Bindings) -> Option<(String, Option<usize>, usize)> {
        if cx.locals.is_empty() {
            return None;
        }
        let name = self.ident(i)?;
        if self.qualified(i) || !self.punct(i + 1, b'.') || !self.punct(i + 3, b'(') {
            return None;
        }
        let rel = cx.locals.iter().rev().find(|l| l.0 == name).map(|l| &l.1)?;
        match self.ident(i + 2)? {
            "pop" if self.punct(i + 4, b')') => Some((join(rel, ".."), None, i + 5)),
            "push" if self.is_str(i + 4) && self.punct(i + 5, b')') => {
                let segment = self.text(i + 4)?;
                (!segment.starts_with('/')).then(|| (join(rel, &segment), Some(i + 4), i + 6))
            }
            _ => None,
        }
    }

    /// Whether `name` is assigned between the tokens `from` and `to`
    /// (`name = …`): what it holds then is not followed.
    fn assigned(&self, name: &str, from: usize, to: usize) -> bool {
        (from..self.toks.len().min(to.saturating_add(1))).any(|k| {
            self.ident(k) == Some(name)
                && !self.qualified(k)
                && !self.declared(k)
                && self.punct(k + 1, b'=')
                && !self.punct(k + 2, b'=')
                && !self.punct(k + 2, b'>')
        })
    }

    /// Whether `name.pop()` is called in a loop between the tokens `from` and
    /// `to`: a search towards the root.
    fn popped_in_a_loop(&self, name: &str, from: usize, to: usize) -> bool {
        let to = self.toks.len().min(to.saturating_add(1));
        let pops: Vec<usize> = (from..to)
            .filter(|&k| {
                self.ident(k) == Some(name)
                    && !self.qualified(k)
                    && self.punct(k + 1, b'.')
                    && self.ident(k + 2) == Some("pop")
            })
            .collect();
        if pops.is_empty() {
            return false;
        }
        // The bodies of the loops: `loop {`, `while … {`, `for … in … {`.
        (from..to).any(|k| {
            let Some(word) = self.ident(k) else {
                return false;
            };
            if !matches!(word, "loop" | "while" | "for") {
                return false;
            }
            let Some(open) = (k + 1..to).find(|&j| self.punct(j, b'{') || self.punct(j, b';'))
            else {
                return false;
            };
            if !self.punct(open, b'{')
                || (word == "for" && !(k + 1..open).any(|j| self.ident(j) == Some("in")))
            {
                return false;
            }
            let close = self.matching(open);
            pops.iter().any(|&p| open < p && p < close)
        })
    }

    /// The entries of the uses: each directory raised by the parent steps that
    /// can reach its path ([`Scan::reach`]).
    fn entries(
        &self,
        followed: &Followed,
        found: &Found,
        has: &dyn Fn(usize) -> bool,
    ) -> Vec<Anchored> {
        let Some(modules) = &followed.modules else {
            return Vec::new();
        };
        let mut raises: HashMap<u32, u32> = HashMap::new();
        let mut seen = std::collections::HashSet::new();
        let mut out = Vec::new();
        for u in followed.uses.iter().filter(|u| has(u.tok)) {
            let module = modules.of.get(u.tok).copied().unwrap_or(FILE);
            let raise = *raises
                .entry(module)
                .or_insert_with(|| self.reach(modules.range(module), followed, found));
            let rel = join(&u.rel, &"../".repeat(raise as usize));
            // One entry per directory: the first use of it.
            if seen.insert(rel.clone()) {
                out.push(Anchored {
                    cwd: false,
                    line: self.toks.get(u.tok).map_or(0, |t| self.line(t.start)),
                    rel: rel.into(),
                    pattern: EVERYTHING_BELOW.into(),
                    conditional: false,
                    raised: true,
                });
            }
        }
        out
    }

    /// The parent steps that can reach a path used in the inline module between
    /// the tokens `from` and `to` (the file, for a use outside one): the steps
    /// of the functions the path can be handed to, and those outside a
    /// function. A path that leaves followed code is handed to:
    ///
    /// - the function it is used in;
    /// - a function that calls one of those for its result (it has a return
    ///   type), and so on;
    /// - a function that one of those calls with the path among the arguments
    ///   ([`Scan::hands_on`]), and so on.
    ///
    /// By name, among the functions of the module. A path that code outside
    /// the module raises is not seen, like one that another file raises: the
    /// tests of a file are a module of it, and the code they test is outside.
    /// Neither is one that reaches a function some other way (a field, a
    /// static, a closure kept for later).
    fn reach(&self, (from, to): (usize, usize), followed: &Followed, found: &Found) -> u32 {
        // The functions of the module: they are in the order of the file.
        let lo = followed.functions.partition_point(|f| f.at < from);
        let hi = followed.functions.partition_point(|f| f.at <= to);
        let inside = &followed.functions[lo..hi];
        // The calls of each function: the token of the name.
        let calls: Vec<Vec<usize>> = inside
            .iter()
            .map(|f| {
                (f.open + 1..f.close)
                    .filter(|&k| {
                        self.ident(k).is_some() && self.punct(k + 1, b'(') && !self.declared(k)
                    })
                    .collect()
            })
            .collect();
        let mut by_name: HashMap<&str, Vec<usize>> = HashMap::new();
        let mut callers: HashMap<&str, Vec<usize>> = HashMap::new();
        for (i, f) in inside.iter().enumerate() {
            by_name.entry(f.name.as_str()).or_default().push(i);
            for name in calls[i].iter().filter_map(|&k| self.ident(k)) {
                callers.entry(name).or_default().push(i);
            }
        }
        // The sites are in the order of the file too.
        let has_site = |f: &Function| {
            let next = followed.sites.partition_point(|&s| s <= f.open);
            followed.sites.get(next).is_some_and(|&s| s < f.close)
        };
        let mut handed: Vec<bool> = inside.iter().map(has_site).collect();
        // Only a path created inside a function can reach every caller. A path
        // passed in and returned belongs to that call alone: its arguments are
        // already visible to `hands_on` in the caller.
        let mut work: Vec<usize> = (0..inside.len()).filter(|&i| handed[i]).collect();
        let mut returned = std::collections::HashSet::new();
        while let Some(i) = work.pop() {
            let name = inside[i].name.as_str();
            if inside[i].returns && returned.insert(name) {
                for &j in callers.get(name).into_iter().flatten() {
                    if !handed[j] {
                        handed[j] = true;
                        work.push(j);
                    }
                }
            }
        }
        // With the return sources fixed, revisit a function only if its
        // parameters can also carry the path.
        let mut argument = vec![false; inside.len()];
        work.extend((0..inside.len()).filter(|&i| handed[i]));
        while let Some(i) = work.pop() {
            let on = self.hands_on(
                &inside[i],
                &calls[i],
                argument[i],
                &returned,
                &followed.sites,
            );
            for name in on {
                for &j in by_name.get(name).into_iter().flatten() {
                    if !argument[j] {
                        argument[j] = true;
                        handed[j] = true;
                        work.push(j);
                    }
                }
            }
        }
        // What each token of the module is in: no function (0), a function that is
        // not handed the path (1), one that is (2).
        let mut within = vec![0u8; to.saturating_sub(from) + 1];
        for (f, h) in inside.iter().zip(&handed) {
            let mark = if *h { 2 } else { 1 };
            for w in within
                .iter_mut()
                .take(f.close.saturating_sub(from) + 1)
                .skip(f.open.saturating_sub(from))
            {
                *w = (*w).max(mark);
            }
        }
        let first = found.steps.partition_point(|(at, _)| *at < from);
        found.steps[first..]
            .iter()
            .take_while(|(at, _)| *at <= to)
            .filter(|(at, _)| within.get(at - from).copied().unwrap_or(0) != 1)
            .fold(0u32, |sum, (_, n)| sum.saturating_add(*n))
            .min(MAX_UPS)
    }

    /// The functions that `f`, which has the path, calls with it: the names of
    /// the calls whose arguments, or whose receiver, can hold it. `calls`: the
    /// tokens of the names `f` calls. `argument`: `f` got the path as an
    /// argument, so its parameters hold it. `returned`: the functions that
    /// return it independently of their arguments.
    ///
    /// What holds the path in `f`, by name and for the whole body:
    ///
    /// - a followed path (`sites`) and a call of a function that returns it;
    /// - a `let` whose value has one of these in it, a name that is assigned
    ///   one (`name = …`), and the receiver of a method that is called with one
    ///   (`list.push(path)`);
    /// - a name that the body binds some other way (a pattern, a closure
    ///   parameter, a loop variable): what it is bound to is not looked for.
    ///
    /// A parameter and a `let` without any of this do not hold it:
    /// `place(dir, &exe)` next to a use of the location does not hand the
    /// location to `place`.
    fn hands_on(
        &self,
        f: &Function,
        calls: &[usize],
        argument: bool,
        returned: &std::collections::HashSet<&str>,
        sites: &[usize],
    ) -> Vec<&str> {
        let with_arguments = |k: &usize| !self.punct(k + 2, b')');
        let every = || {
            calls
                .iter()
                .filter(|k| with_arguments(k))
                .filter_map(|&k| self.ident(k))
                .collect()
        };
        let (from, to) = (f.open + 1, f.close);
        // The token that closes each group of the body.
        let mut closes: Vec<usize> = (from..=to).collect();
        let mut open: Vec<usize> = Vec::new();
        for k in from..to {
            match self.toks[k].kind {
                TokKind::Punct(b'(' | b'[' | b'{') => open.push(k),
                TokKind::Punct(b')' | b']' | b'}') => {
                    if let Some(o) = open.pop() {
                        closes[o - from] = k;
                    }
                }
                _ => {}
            }
        }
        for o in open {
            closes[o - from] = to;
        }
        let close = |k: usize| closes.get(k.wrapping_sub(from)).copied().unwrap_or(to);
        // The `;` that ends the statement whose value starts at `start`.
        let statement_end = |start: usize| {
            let mut k = start;
            while k < to {
                match self.toks[k].kind {
                    TokKind::Punct(b';' | b')' | b']' | b'}') => return k,
                    TokKind::Punct(b'(' | b'[' | b'{') => k = close(k),
                    _ => {}
                }
                k += 1;
            }
            to
        };
        // The names the function declares, with what each is given: the
        // parameters, and the `let`s with the tokens of their value.
        let mut holds: HashMap<&str, bool> = HashMap::new();
        let parameters = (f.parameters + 1..f.open)
            .take_while(|&k| !self.punct(k, b'{') && !self.punct(k, b';'));
        for k in parameters {
            if let Some(name) = self.ident(k)
                && (name == "self" || (self.punct(k + 1, b':') && !self.punct(k + 2, b':')))
            {
                holds.insert(name, argument);
            }
        }
        // What gives a name a value: the name, and the tokens of the value.
        let mut given: Vec<(&str, usize, usize)> = Vec::new();
        for k in from..to {
            let Some(name) = self.ident(k) else {
                continue;
            };
            if name == "let" {
                if let Some((_, start)) = self.binding(k) {
                    let at = if self.ident(k + 1) == Some("mut") {
                        k + 2
                    } else {
                        k + 1
                    };
                    if let Some(name) = self.ident(at) {
                        holds.entry(name).or_insert(false);
                        given.push((name, start, statement_end(start)));
                    }
                }
                continue;
            }
            if self.qualified(k) || self.declared(k) || (k > 0 && self.punct(k - 1, b'.')) {
                continue;
            }
            // `name = …;`
            if self.punct(k + 1, b'=') && !self.punct(k + 2, b'=') && !self.punct(k + 2, b'>') {
                given.push((name, k + 2, statement_end(k + 2)));
            }
            // `name.method(…)`
            if self.punct(k + 1, b'.') && self.ident(k + 2).is_some() && self.punct(k + 3, b'(') {
                given.push((name, k + 4, close(k + 3)));
            }
        }
        // A token that can hold the path. Until nothing more does.
        let source = |k: usize, holds: &HashMap<&str, bool>| -> bool {
            if sites.binary_search(&k).is_ok() {
                return true;
            }
            let Some(name) = self.ident(k) else {
                return false;
            };
            if self.punct(k + 1, b'(') {
                return returned.contains(name);
            }
            // A macro, a segment of a path, a field, the name of a field or of
            // a parameter (`name: …`).
            if self.punct(k + 1, b'!')
                || (k > 0 && self.punct(k - 1, b'.'))
                || (k > 1 && self.punct(k - 1, b':') && self.punct(k - 2, b':'))
                || self.punct(k + 1, b':')
                || NO_VALUES.contains(&name)
                || name.starts_with(|c: char| c.is_ascii_uppercase())
            {
                return false;
            }
            // A name the body binds in a way that is not read holds it.
            holds.get(name).copied().unwrap_or(true)
        };
        let mut before: Vec<u32> = Vec::new();
        for _ in 0..HANDED_LOOKS {
            before.clear();
            before.push(0);
            for k in from..to {
                before.push(before[k - from] + u32::from(source(k, &holds)));
            }
            let has = |a: usize, b: usize| {
                let (a, b) = (a.clamp(from, to), b.clamp(from, to));
                a < b && before[b - from] > before[a - from]
            };
            let mut more = false;
            for &(name, a, b) in &given {
                if holds.get(name) != Some(&true) && has(a, b) {
                    holds.insert(name, true);
                    more = true;
                }
            }
            if more {
                continue;
            }
            return calls
                .iter()
                .filter(|&&k| {
                    // A path that starts the arguments is found at their `(`.
                    if has(k + 1, close(k + 1)) {
                        return true;
                    }
                    // The receiver: the name its fields are of, or anything else.
                    let mut root = k;
                    while root >= 2 && self.punct(root - 1, b'.') && self.ident(root - 2).is_some()
                    {
                        root -= 2;
                    }
                    root < k
                        && if root >= 1 && self.punct(root - 1, b'.') {
                            true
                        } else {
                            source(root, &holds)
                        }
                })
                .filter_map(|&k| self.ident(k))
                .collect();
        }
        every()
    }

    /// Whether a string between the tokens `from` and `to` takes `name` as a
    /// format argument (`format!("{name}/x")`): a use that is not a token.
    fn captured(&self, name: &str, from: usize, to: usize) -> bool {
        let plain = format!("{{{name}}}");
        let formatted = format!("{{{name}:");
        self.toks
            .iter()
            .enumerate()
            .skip(from)
            .take_while(|(i, _)| *i <= to)
            .filter(|(_, t)| matches!(t.kind, TokKind::Str(_)))
            .any(|(_, t)| {
                let bytes = t.bytes(self.src);
                memchr::memmem::find(bytes, plain.as_bytes()).is_some()
                    || memchr::memmem::find(bytes, formatted.as_bytes()).is_some()
            })
    }

    /// Whether every use of the function `f` is a call this file follows: it is
    /// not visible outside the module it is in (the file, outside an inline
    /// module), that module has no child in another file, and in the module
    /// the name is only ever called, without arguments. `occurrences`: where
    /// the name is in the file.
    fn private(&self, f: &Function, modules: &Modules, occurrences: Option<&Vec<usize>>) -> bool {
        // `pub`, `pub(crate)` before `fn`, behind the other qualifiers.
        let visible = (f.at.saturating_sub(8)..f.at)
            .rev()
            .take_while(|&k| {
                !self.punct(k, b';')
                    && !self.punct(k, b'{')
                    && !self.punct(k, b'}')
                    && !self.punct(k, b']')
            })
            .any(|k| self.ident(k) == Some("pub"));
        let module = modules.of.get(f.at).copied().unwrap_or(FILE);
        if visible || modules.has_children_elsewhere(module) {
            return false;
        }
        let (from, to) = modules.range(module);
        occurrences.into_iter().flatten().all(|&k| {
            // A declaration, a method of that name, or a call. Outside the module
            // the name alone is something else: only a path can name the function.
            self.declared(k)
                || (k > 0 && self.punct(k - 1, b'.'))
                || (!self.qualified(k)
                    && (k < from || k > to || (self.punct(k + 1, b'(') && self.punct(k + 2, b')'))))
        })
    }

    /// `let [mut] NAME [: T] =`, `const NAME: T =` or `static [mut] NAME: T =`
    /// at `i`: the name and the first token of the value.
    fn binding(&self, i: usize) -> Option<(String, usize)> {
        if !matches!(self.ident(i)?, "let" | "const" | "static") {
            return None;
        }
        let mut at = i + 1;
        if self.ident(at) == Some("mut") {
            at += 1;
        }
        let name = self.ident(at)?.to_owned();
        at += 1;
        // The type, up to the `=` of the binding.
        let limit = (at + 64).min(self.toks.len());
        let mut depth = 0usize;
        while at < limit {
            match self.toks[at].kind {
                TokKind::Punct(b'(' | b'[' | b'<') => depth += 1,
                TokKind::Punct(b')' | b']' | b'>') => depth = depth.saturating_sub(1),
                TokKind::Punct(b'=') if depth == 0 => {
                    // `==`, `=>` are no binding.
                    return (!self.punct(at + 1, b'=') && !self.punct(at + 1, b'>'))
                        .then_some((name, at + 1));
                }
                TokKind::Punct(b';' | b'{' | b'}') => return None,
                _ => {}
            }
            at += 1;
        }
        None
    }

    /// A path from the crate's location that starts at token `i`: where it is
    /// when it leaves what is followed (relative to the crate's directory),
    /// whether every part of it was a literal, and the token after it.
    /// `used` gets the tokens that are part of the path.
    ///
    /// Uses an explicit stack bounded by [`MAX_PATH_DEPTH`] instead of
    /// recursion so deeply nested parentheses, `concat!(…)` calls, or path
    /// constructors cannot overflow the call stack.
    fn path(&self, i: usize, cx: &Bindings, used: &mut Vec<usize>) -> PathMatch {
        let mut frames: Vec<PathFrame> = Vec::new();
        let mut at = i;
        let (mut rel, mut exact, mut end) = loop {
            while self.punct(at, b'&') {
                at += 1;
            }
            // `(…)`.
            if self.punct(at, b'(') {
                if frames.len() >= MAX_PATH_DEPTH {
                    return PathMatch::Overflow;
                }
                frames.push(PathFrame::Group(at));
                at += 1;
                continue;
            }
            // The last segment of a path of identifiers: `std::env::var`, `Path::new`.
            let mut last = at;
            if self.ident(last).is_none() {
                return PathMatch::None;
            }
            while self.punct(last + 1, b':')
                && self.punct(last + 2, b':')
                && self.ident(last + 3).is_some()
            {
                last += 3;
            }
            let Some(name) = self.ident(last) else {
                return PathMatch::None;
            };
            let qualifier = (last > at).then(|| self.ident(last - 3)).flatten();
            // `env!("CARGO_MANIFEST_DIR")`, `file!()`, `concat!(…)`.
            if self.punct(last + 1, b'!') {
                let open = last + 2;
                match name {
                    "env" if self.text(open + 1).as_deref() == Some(MANIFEST_DIR) => {
                        break (String::new(), true, self.matching(open) + 1);
                    }
                    // The file itself, taken as the crate's directory: not followed, so that
                    // its parent steps count for the file (they lead up from there).
                    "file" if self.punct(open + 1, b')') => {
                        break (String::new(), false, open + 2);
                    }
                    "format" => {
                        let Some((prefix, exact)) = self.manifest_format(open) else {
                            return PathMatch::None;
                        };
                        used.push(open + 1);
                        break (prefix, exact, self.matching(open) + 1);
                    }
                    "concat"
                        if matches!(
                            self.toks.get(open).map(|t| t.kind),
                            Some(TokKind::Punct(b'(' | b'[' | b'{'))
                        ) =>
                    {
                        if frames.len() >= MAX_PATH_DEPTH {
                            return PathMatch::Overflow;
                        }
                        frames.push(PathFrame::Concat(open));
                        at = open + 1;
                        continue;
                    }
                    _ => return PathMatch::None,
                }
            }
            if self.punct(last + 1, b'(') {
                let open = last + 1;
                match name {
                    // `std::env::var("CARGO_MANIFEST_DIR")`: what cargo sets when it runs
                    // the test.
                    "var" | "var_os" if self.text(open + 1).as_deref() == Some(MANIFEST_DIR) => {
                        break (String::new(), true, self.matching(open) + 1);
                    }
                    // `Path::new(…)`, `PathBuf::from(…)`, `String::from(…)`.
                    "new" | "from"
                        if qualifier.is_some_and(|q| {
                            q.contains("Path") || matches!(q, "String" | "OsStr" | "OsString")
                        }) =>
                    {
                        if frames.len() >= MAX_PATH_DEPTH {
                            return PathMatch::Overflow;
                        }
                        frames.push(PathFrame::Group(open));
                        at = open + 1;
                        continue;
                    }
                    // A function of this file that returns a followed path.
                    _ if last == at && self.punct(open + 1, b')') && !self.declared(at) => {
                        let Some(rel) = cx.returns.get(name) else {
                            return PathMatch::None;
                        };
                        break (rel.clone(), true, open + 2);
                    }
                    _ => return PathMatch::None,
                }
            }
            // A name that holds a followed path.
            if last == at && !self.punct(at + 1, b':') && !self.declared(at) {
                let Some(rel) = cx.get(name) else {
                    return PathMatch::None;
                };
                break (rel.clone(), true, at + 1);
            }
            return PathMatch::None;
        };

        loop {
            self.methods(&mut rel, &mut exact, &mut end, used);
            match frames.pop() {
                None => return PathMatch::Path(rel, exact, end),
                Some(PathFrame::Group(open)) => {
                    (rel, exact, end) = self.closed(rel, exact, end, self.matching(open));
                }
                Some(PathFrame::Concat(open)) => {
                    let Some(next) = self.concat_tail(rel, exact, end, open, used) else {
                        return PathMatch::None;
                    };
                    (rel, exact, end) = next;
                }
            }
        }
    }

    /// Follows chained methods called on a path while every part of it is
    /// known.
    fn methods(&self, rel: &mut String, exact: &mut bool, at: &mut usize, used: &mut Vec<usize>) {
        while *exact {
            if self.punct(*at, b'?') {
                *at += 1;
                continue;
            }
            if !self.punct(*at, b'.') {
                break;
            }
            let Some(method) = self.ident(*at + 1) else {
                break;
            };
            if !self.punct(*at + 2, b'(') {
                break;
            }
            let close = self.matching(*at + 2);
            let argument = *at + 3;
            let literal = (close == argument + 1 && self.is_str(argument))
                .then(|| self.text(argument))
                .flatten();
            match (method, literal) {
                (name, Some(segment)) if JOIN_FNS.contains(&name) && !segment.starts_with('/') => {
                    *rel = join(rel, &segment);
                    used.push(argument);
                }
                ("parent", None) if close == argument => {
                    *rel = join(rel, "..");
                    used.push(*at + 1);
                }
                // `.and_then(Path::parent)`.
                ("and_then" | "map", None)
                    if close == argument + 4
                        && self.punct(argument + 1, b':')
                        && self.punct(argument + 2, b':')
                        && self.ident(argument + 3) == Some("parent") =>
                {
                    *rel = join(rel, "..");
                    used.push(argument + 3);
                }
                (name, _) if SAME_PATH.contains(&name) => {}
                // It leaves here: a segment that is not a literal, a function that is
                // not known. The literal directories a format string starts with are
                // still where it goes: `.join(format!("fixtures/{name}.json"))`.
                (name, None) if JOIN_FNS.contains(&name) => {
                    if let Some(prefix) = self.format_prefix(argument) {
                        *rel = join(rel, &prefix);
                    }
                    *exact = false;
                    break;
                }
                _ => {
                    *exact = false;
                    break;
                }
            }
            *at = close + 1;
        }
    }

    /// Finishes `concat!(<path>, "literal", …)` opened at `open` once its first
    /// argument has been followed to `(rel, exact, at)`.
    fn concat_tail(
        &self,
        rel: String,
        exact: bool,
        mut at: usize,
        open: usize,
        used: &mut Vec<usize>,
    ) -> Option<(String, bool, usize)> {
        let close = self.matching(open);
        // The literals that follow are the rest of the path.
        let mut rest = String::new();
        let mut literals = Vec::new();
        while exact && self.punct(at, b',') && self.is_str(at + 1) {
            rest.push_str(&self.text(at + 1)?);
            literals.push(at + 1);
            at += 2;
        }
        if self.punct(at, b',') {
            at += 1;
        }
        if at != close || !rest.starts_with('/') {
            // Text that is not followed, or that goes on in the last segment:
            // the path is somewhere below the directory around it.
            let around = if rest.is_empty() || rest.starts_with('/') {
                rel
            } else {
                join(&rel, "..")
            };
            return Some((around, false, if at == close { close + 1 } else { at }));
        }
        used.extend(literals);
        Some((join(&rel, rest.trim_start_matches('/')), true, close + 1))
    }

    /// `format!("{}/fixtures/{case}", env!("CARGO_MANIFEST_DIR"))` names
    /// `fixtures`, not the entire crate. Only consume the macro when no other
    /// arguments or later parent steps would be hidden from the scan.
    fn manifest_format(&self, open: usize) -> Option<(String, bool)> {
        let arg = open + 3;
        if !self.punct(open + 2, b',')
            || self.ident(arg) != Some("env")
            || !self.punct(arg + 1, b'!')
            || !self.punct(arg + 2, b'(')
            || self.text(arg + 3).as_deref() != Some(MANIFEST_DIR)
            || !self.punct(arg + 4, b')')
        {
            return None;
        }
        let end = arg + 5;
        if end + usize::from(self.punct(end, b',')) != self.matching(open) {
            return None;
        }
        let text = self.text(open + 1)?;
        let path = placeholders_to_holes(text.strip_prefix("{}/")?);
        let Some((literal, rest)) = path.split_once(HOLE) else {
            return Some((join("", &path), true));
        };
        if rest.contains("..") {
            return None;
        }
        let (dirs, _) = literal.rsplit_once('/').unwrap_or(("", literal));
        Some((join("", dirs), false))
    }

    /// The directories that the format string of `format!(…)` at token `i`
    /// starts with: `a/b` of `format!("a/b/{name}.json")`.
    fn format_prefix(&self, i: usize) -> Option<String> {
        let mut at = i;
        while self.punct(at, b'&') {
            at += 1;
        }
        if self.ident(at) != Some("format") || !self.punct(at + 1, b'!') {
            return None;
        }
        let text = self.text(at + 3)?;
        let literal = text.split('{').next().unwrap_or_default();
        let (dirs, _) = literal.rsplit_once('/')?;
        (!dirs.is_empty() && !dirs.starts_with('/') && !dirs.split('/').any(|s| s == ".."))
            .then(|| dirs.to_owned())
    }

    /// A path that was followed inside a group up to the token `end`: the
    /// group as a whole when the path fills it (`close`), otherwise the path
    /// leaves at `end`, and what comes after it in the group is scanned on.
    fn closed(&self, rel: String, exact: bool, end: usize, close: usize) -> (String, bool, usize) {
        if end == close {
            (rel, exact, close + 1)
        } else {
            (rel, false, end)
        }
    }

    /// Whether the identifier at `i` is declared there (`let x`, `let mut x`).
    fn declared(&self, i: usize) -> bool {
        i > 0
            && matches!(
                self.ident(i - 1),
                Some("let" | "mut" | "const" | "static" | "fn")
            )
    }
}

/// The variable cargo sets to the directory of the package's manifest.
const MANIFEST_DIR: &str = "CARGO_MANIFEST_DIR";

/// Without one of these a file does not use its location.
const ANCHORS: &[&[u8]] = &[b"CARGO_MANIFEST_DIR", b"file!"];

/// `rel` with the relative path `segment` joined onto it, normalized: no `.`,
/// and `..` only at the start.
fn join(rel: &str, segment: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    for s in rel.split('/').chain(segment.split('/')) {
        match s {
            "" | "." => {}
            ".." if out.last().is_some_and(|l| *l != "..") => {
                out.pop();
            }
            s => out.push(s),
        }
    }
    out.join("/")
}

/// The format string `s` with its placeholders as holes: `{}`, `{name}`,
/// `{0:?}` are [`HOLE`], `{{` and `}}` are braces.
fn placeholders_to_holes(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '{' if chars.peek() == Some(&'{') => {
                chars.next();
                out.push('{');
            }
            '}' if chars.peek() == Some(&'}') => {
                chars.next();
                out.push('}');
            }
            '{' => {
                let mut closed = false;
                for inner in chars.by_ref() {
                    if inner == '}' {
                        closed = true;
                        break;
                    }
                }
                if closed {
                    out.push(HOLE);
                }
            }
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shapes(src: &str) -> Vec<String> {
        names(src.as_bytes(), false)
            .names
            .iter()
            .map(|n| match &n.rest {
                Some(rest) => format!("{} [{rest}]", n.shape),
                None => n.shape.to_string(),
            })
            .collect()
    }

    fn anchored(src: &str) -> Vec<String> {
        names(src.as_bytes(), false)
            .anchored
            .iter()
            .map(|a| a.rel.to_string())
            .collect()
    }

    #[test]
    fn strings_and_path_arguments() {
        let src = r##"
const SCHEMA: &str = "schemas/job.json";
fn load(dir: &Path, name: &str) {
    std::fs::read(dir.join("fixtures").join(name));
    run("cargo", r#"raw/text.txt"#, b"bytes/data.bin");
    let _ = "word";
}
"##;
        assert_eq!(
            shapes(src),
            [
                "schemas/job.json",
                "fixtures",
                "raw/text.txt",
                "bytes/data.bin"
            ]
        );
    }

    #[test]
    fn a_bare_word_is_a_name_only_as_a_path_argument() {
        assert_eq!(shapes(r#"fn f() { call("fixtures"); }"#), [] as [&str; 0]);
        assert_eq!(shapes(r#"fn f() { Path::new("fixtures"); }"#), ["fixtures"]);
        assert_eq!(
            shapes(r#"fn f() { PathBuf::from("fixtures"); }"#),
            ["fixtures"]
        );
        assert_eq!(shapes(r#"fn f() { p.push("fixtures"); }"#), ["fixtures"]);
        assert_eq!(
            shapes(r#"fn f() { String::from("fixtures"); }"#),
            [] as [&str; 0]
        );
    }

    #[test]
    fn consecutive_literal_segments_are_one_literal() {
        assert_eq!(
            shapes(
                r#"fn f() { root.join("turborepo-tests").join("integration").join("fixtures"); }"#
            ),
            ["turborepo-tests/integration/fixtures"]
        );
        assert_eq!(
            shapes(r#"fn f() { root.join_components(&["src", "routes.rs"]); }"#),
            ["src/routes.rs"]
        );
        // A segment that is not a literal ends the run.
        assert_eq!(
            shapes(r#"fn f() { root.join("src").join(name).join("out"); }"#),
            ["src", "out"]
        );
        // An absolute segment starts again.
        assert_eq!(
            shapes(r#"fn f() { root.join("src").join("/etc/hosts"); }"#),
            ["src", "etc/hosts"]
        );
    }

    #[test]
    fn placeholders_of_a_format_string_are_holes() {
        assert_eq!(
            shapes(r#"fn f() { format!("configs/{name}.yaml"); }"#),
            ["configs [*.yaml]"]
        );
        assert_eq!(
            shapes(r#"fn f() { format!("{}/fixtures/{:?}.json", a, b); }"#),
            ["fixtures [*.json]"]
        );
        assert_eq!(placeholders_to_holes("a{{b}}c"), "a{b}c");
    }

    #[test]
    fn messages_and_silent_attributes_are_no_names() {
        let src = r#"
#[doc = "docs/guide.md"]
#[cfg(feature = "extra/feature.rs")]
#[derive(Debug)]
#[error("cannot read {path}/config.json")]
struct E;
fn f() {
    panic!("missing fixtures/a.json");
    println!("wrote out/report.txt");
    tracing::warn!("skipping logs/app.log");
    x.expect("needs data/x.bin");
    y.context("reading cache/y.bin")?;
    let _ = include_str!("embedded/z.txt");
    let _ = env!("vars/NAME.txt");
}
"#;
        assert_eq!(shapes(src), [] as [&str; 0]);
    }

    #[test]
    fn values_of_other_attributes_and_arguments_of_messages_are_names() {
        let src = r#"
#[test_case("fixtures/pnpm8.yaml")]
fn f() {
    panic!("{}", std::fs::read_to_string("data/input.txt").unwrap());
}
"#;
        assert_eq!(shapes(src), ["fixtures/pnpm8.yaml", "data/input.txt"]);
    }

    #[test]
    fn testing_a_prefix_does_not_climb() {
        let src = r#"fn read(s: &str) {
            let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../data/cases");
            if s.starts_with("../") { inspect(root); }
        }"#;
        assert_eq!(anchored(src), ["../data/cases"]);
        assert_eq!(
            names(br#"fn f() { x.contains("../".to_owned() + tail); }"#, false).ups,
            1
        );
    }

    #[test]
    fn repeated_parent_of_a_shared_item_is_one_step() {
        let src = r#"fn read() {
            let paths = list(Path::new(env!("CARGO_MANIFEST_DIR")).join("../data/cases"));
            for p in &paths {
                let dir = p.parent().unwrap();
                inspect(dir);
                let first = Input { dir };
                compare(first, Input { dir: p.parent().unwrap() });
            }
        }"#;
        assert_eq!(anchored(src), ["../data"]);
        for step in [
            "let p = dir;",
            "let (p, _) = (dir, 1);",
            "let Input { dir: p } = Input { dir };",
            "let p = p.parent().unwrap();",
            "inspect(p.parent().unwrap().parent());",
        ] {
            let changed = src.replace("inspect(dir);", step);
            assert!(
                anchored(&changed)
                    .iter()
                    .any(|dir| matches!(dir.as_str(), ".." | "../..")),
                "{step}"
            );
        }
    }

    #[test]
    fn parent_steps_are_counted() {
        let n = names(
            br#"fn f(p: &Path) { p.parent(); p.join("../../shared/a.json"); v.pop(); }"#,
            false,
        );
        assert_eq!(n.ups, 4);
        assert!(n.names[0].climbs);
        assert_eq!(&*n.names[0].shape, "shared/a.json");
        let n = names(b"fn f(p: &Path) { p.ancestors(); }", false);
        assert_eq!(n.ups, MAX_UPS);
    }

    #[test]
    fn what_is_no_step_of_a_path() {
        // A collection that is popped, a string that is compared, a method with
        // an argument.
        let src = r#"
fn normalize(path: &str, graph: &Graph) -> String {
    let mut segments: Vec<&str> = Vec::new();
    let mut queue = vec![path];
    for part in path.split('/') {
        match part {
            "." => {}
            ".." => {
                segments.pop();
            }
            part => segments.push(part),
        }
    }
    if part == ".." || part != "../.." {}
    queue.pop();
    graph.ancestors(&node);
    graph.parent(node);
    segments.join("/")
}
"#;
        assert_eq!(names(src.as_bytes(), false).ups, 0);
        // A name whose declaration says nothing can be a path.
        assert_eq!(names(b"fn f(p: &mut PathBuf) { p.pop(); }", false).ups, 1);
        assert_eq!(names(b"fn f() { self.dir.pop(); }", false).ups, 1);
    }

    #[test]
    fn a_local_that_is_moved() {
        let src = r#"
fn fixtures() {
    let mut dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    dir.pop();
    dir.pop();
    dir.push("tests/fixtures");
    read_dir(&dir);
}
"#;
        let n = names(src.as_bytes(), false);
        assert_eq!(
            n.anchored.iter().map(|a| &*a.rel).collect::<Vec<_>>(),
            ["../../tests/fixtures"]
        );
        assert_eq!(n.ups, 0);
        assert!(n.names.is_empty());
        // A loop that pops it searches towards the root.
        let src = r#"
fn root() {
    let mut dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    while !dir.join("Cargo.lock").exists() {
        dir.pop();
    }
    read(dir.join("Cargo.lock"));
}
"#;
        let raised = anchored(src);
        assert!(
            raised.iter().all(|r| r.split('/').all(|s| s == "..")),
            "{raised:?}"
        );
        // One that is assigned is not followed: where it is bound says where it is,
        // and the steps of the function raise it.
        let src = r#"
fn root() {
    let mut dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    dir = dir.parent().unwrap();
    read(dir);
}
"#;
        assert_eq!(anchored(src), [".."]);
    }

    #[test]
    fn only_an_isolated_trailing_test_module_can_be_ignored_by_dependents() {
        let src = "pub fn f() {}\n#[cfg(test)] mod checks { fn case() { old() } }";
        assert!(only_test_module_changed(
            src,
            &src.replace("old()", "new()")
        ));
        for source in [
            format!("proc! {{ {src} }}"),
            format!("{src}\npub fn later() {{}}"),
            format!("const TEXT: &str = r#\"{src}\"#;"),
            src.replace("#[cfg(test)]", "#[cfg(any(test, unix))]"),
            src.replace("#[cfg(test)]", "#[instrument]\n#[cfg(test)]"),
            src.replace("old()", "old(]"),
        ] {
            assert!(
                !only_test_module_changed(&source, &source.replace("old", "new")),
                "{source}"
            );
        }
        assert!(!only_test_module_changed(src, &src.replace("fn f", "fn g")));
    }

    #[test]
    fn the_code_that_only_the_tests_have() {
        let src = r#"
const SCHEMA: &str = "schemas/job.json";
pub fn load(dir: &Path) {
    read(dir.join("data/a.json"));
}
#[cfg(test)]
const FIXTURE: &str = "fixtures/one.json";
#[cfg(test)]
mod tests {
    fn fixture() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
    }
    #[test]
    fn loads() {
        load(&fixture().join("cases/b.json"));
    }
}
#[tokio::test(flavor = "multi_thread")]
async fn serves() {
    get("static/index.html");
}
#[cfg(any(test, feature = "testing"))]
pub fn helper() {
    read("shared/helper.json");
}
"#;
        let (always, tests) = names_by_build(src.as_bytes(), false);
        let shapes = |n: &Names| {
            n.names
                .iter()
                .map(|x| x.shape.to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            shapes(&always),
            ["schemas/job.json", "data/a.json", "shared/helper.json"]
        );
        assert!(always.anchored.is_empty());
        assert_eq!(always.cwd, None);
        assert_eq!(shapes(&tests), ["fixtures/one.json", "static/index.html"]);
        assert_eq!(
            tests.anchored.iter().map(|a| &*a.rel).collect::<Vec<_>>(),
            ["tests/fixtures/cases/b.json"]
        );
        // The tests run in the package directory.
        assert_eq!(tests.cwd, Some(1));
        // A file of tests, and one that is only compiled for them.
        let src = br#"fn fixture() { read("fixtures/one.json"); }"#;
        let (always, tests) = names_by_build(src, true);
        assert!(always.is_empty());
        assert_eq!(shapes(&tests), ["fixtures/one.json"]);
        let src = b"#![cfg(test)]\nfn fixture() { read(\"fixtures/one.json\"); }";
        let (always, tests) = names_by_build(src, false);
        assert!(always.is_empty());
        assert_eq!(shapes(&tests), ["fixtures/one.json"]);
        // An inline module's inner attribute does not hide production paths.
        let src = r#"
pub fn load() {
    read("data/a.json");
}
mod tests {
    #![cfg(test)]
    fn fixture() {
        read("fixtures/one.json");
    }
}
"#;
        let (always, tests) = names_by_build(src.as_bytes(), false);
        assert_eq!(shapes(&always), ["data/a.json"]);
        assert_eq!(shapes(&tests), ["fixtures/one.json"]);
        // A file without tests has nothing of theirs.
        let (always, tests) = names_by_build(br#"fn f() { read("data/a.json"); }"#, false);
        assert_eq!(shapes(&always), ["data/a.json"]);
        assert!(tests.is_empty());
    }

    #[test]
    fn the_working_directory() {
        assert_eq!(names(b"fn f() {}", false).cwd, None);
        assert_eq!(names(b"fn f() {}", true).cwd, Some(1));
        assert_eq!(
            names(b"fn f() {\n  std::env::current_dir();\n}", false).cwd,
            Some(2)
        );
        assert_eq!(
            names(b"fn f() {\n\n  read_dir(\".\");\n}", false).cwd,
            Some(3)
        );
        // The directory a started process is given is not this one's.
        assert_eq!(
            names(
                b"fn f(dir: &Path) { Command::new(\"git\").current_dir(dir); }",
                false
            )
            .cwd,
            None
        );
        // Held against other text, it is no directory.
        for src in [
            "fn f(s: &str) -> bool { s.starts_with(\"./\") }",
            "fn f(dir: &Path) -> PathBuf { dir.join(\".\") }",
            "fn f(s: &str) -> &str { s.strip_prefix(\"./\").unwrap_or(s) }",
            "fn f(s: &str) -> bool { s == \".\" }",
            "fn f(s: &str) -> bool { match s { \".\" => true, _ => false } }",
        ] {
            assert_eq!(names(src.as_bytes(), false).cwd, None, "{src}");
        }
    }

    #[test]
    fn a_file_with_tests() {
        assert!(has_tests(b"#[test]\nfn t() {}"));
        assert!(has_tests(b"#[cfg(test)]\nmod tests;"));
        assert!(has_tests(b"#[tokio::test]\nasync fn t() {}"));
        assert!(has_tests(b"#[tokio::test(flavor = \"multi_thread\")]"));
        assert!(!has_tests(b"fn test() {}"));
    }

    #[test]
    fn the_location_is_followed_through_an_expression() {
        // It leaves as it is: everything below the crate.
        assert_eq!(
            anchored(r#"fn f() { call(PathBuf::from(env!("CARGO_MANIFEST_DIR"))); }"#),
            [""]
        );
        assert_eq!(
            anchored(
                r#"fn f(name: &str) { Path::new(env!("CARGO_MANIFEST_DIR")).join("../../lockfile-tests/fixtures").join(name); }"#
            ),
            ["../../lockfile-tests/fixtures"]
        );
        assert_eq!(
            anchored(
                r#"fn f() { Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().join("shared"); }"#
            ),
            ["../shared"]
        );
        assert_eq!(
            anchored(
                r#"const F: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/a.json");"#
            ),
            ["tests/data/a.json"]
        );
        assert_eq!(
            anchored(r#"fn f() { std::env::var("CARGO_MANIFEST_DIR").unwrap(); }"#),
            [""]
        );
        // The parent steps and the strings of a followed path are the path's.
        let n = names(
            br#"fn f() { Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").join("pnpm-lock.yaml"); }"#,
            false,
        );
        assert_eq!(n.ups, 0);
        assert!(n.names.is_empty());
        assert_eq!(&*n.anchored[0].rel, "../../pnpm-lock.yaml");
    }

    #[test]
    fn the_location_is_followed_through_a_binding() {
        let src = r#"
fn f() {
    let manifest_dir = env!("CARGO_MANIFEST_DIR");
    let lockfile = std::path::Path::new(manifest_dir)
        .join("../..")
        .join("pnpm-lock.yaml");
    read(&lockfile);
}
"#;
        // The uses of the names say where the path goes: the bindings add nothing.
        let n = names(src.as_bytes(), false);
        assert_eq!(
            n.anchored.iter().map(|a| &*a.rel).collect::<Vec<_>>(),
            ["../../pnpm-lock.yaml"]
        );
        assert_eq!(n.ups, 0);
        // A use in a format string is not seen: the binding says where it is.
        assert_eq!(
            anchored(
                r#"fn f() { let dir = env!("CARGO_MANIFEST_DIR"); read(format!("{dir}/data")); }"#
            ),
            [""]
        );
        // A name bound again to something else no longer holds the path.
        let src = r#"
fn f() {
    let dir = env!("CARGO_MANIFEST_DIR");
    let dir = tempdir();
    dir.join("../x");
}
"#;
        let n = names(src.as_bytes(), false);
        assert!(n.anchored.is_empty());
        assert_eq!(n.ups, 1);
        // A name of another function holds nothing.
        let src = r#"
fn f() {
    let root = env!("CARGO_MANIFEST_DIR");
    read(root);
}
fn g(root: &Path) {
    root.join("data/a.json");
}
"#;
        let n = names(src.as_bytes(), false);
        assert_eq!(n.anchored.iter().map(|a| &*a.rel).collect::<Vec<_>>(), [""]);
        assert_eq!(&*n.names[0].shape, "data/a.json");
    }

    #[test]
    fn the_location_is_followed_through_a_function() {
        let src = r#"
fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("crate is under <repo>/crates")
        .to_owned()
}
fn fixtures() -> PathBuf {
    repo_root().join("tests/fixtures")
}
fn load(name: &str) {
    read(fixtures().join("lockfiles").join(name));
    read(repo_root().join(format!("tests/cases/{name}/input.json")));
    self.repo_root().join("elsewhere");
}
"#;
        let n = names(src.as_bytes(), false);
        // The method of the same name is no call of the function.
        assert_eq!(
            n.anchored.iter().map(|a| &*a.rel).collect::<Vec<_>>(),
            ["../../tests/fixtures/lockfiles", "../../tests/cases"]
        );
        assert_eq!(n.ups, 0);
        // A function that other code can call says where its path is.
        assert_eq!(
            anchored(
                r#"pub fn root() -> PathBuf { PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("data") }"#
            ),
            ["data"]
        );
        assert_eq!(
            anchored(
                r#"mod child; fn root() -> PathBuf { PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("data") }"#
            ),
            ["data"]
        );
        // One that nothing calls says nothing.
        assert!(
            anchored(r#"fn root() -> PathBuf { PathBuf::from(env!("CARGO_MANIFEST_DIR")) }"#)
                .is_empty()
        );
    }

    #[test]
    fn a_path_is_raised_by_the_parent_steps_of_the_functions_it_is_handed_to() {
        // The code that is tested is outside the module of the tests.
        let src = r#"
fn walk(p: &Path) {
    p.parent();
    p.parent();
}
#[cfg(test)]
mod tests {
    fn fixture(name: &str) -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../testkit/fixtures/go").join(name)
    }
}
"#;
        let n = names(src.as_bytes(), false);
        assert_eq!(n.ups, 2);
        assert_eq!(&*n.anchored[0].rel, "../testkit/fixtures/go");
        assert!(n.anchored[0].raised);
        // A function that calls for the path, one that is called with it, and one
        // that neither does.
        let src = r#"
mod tests {
    fn fixture(name: &str) -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../testkit/fixtures/go").join(name)
    }
    fn case() {
        let dir = fixture("basic");
        check(&dir);
        dir.parent();
    }
    fn check(p: &Path) {
        p.parent();
    }
    fn unrelated(p: &Path) {
        p.ancestors();
    }
}
"#;
        assert_eq!(anchored(src), ["../testkit"]);
        // A function without a return type hands nothing back.
        let src = r#"
fn copy_fixture(to: &Path) {
    copy(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures"), to);
}
fn case(dir: &Path) {
    copy_fixture(dir);
    dir.parent();
}
"#;
        assert_eq!(anchored(src), ["tests/fixtures"]);
        // A step outside a function can be anyone's.
        let src = r#"
const UP: &str = "../..";
fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/go").join(name)
}
"#;
        assert_eq!(anchored(src), ["tests"]);
    }

    #[test]
    fn a_function_that_only_spells_the_location_is_followed() {
        // The variable as cargo sets it for the test, else as it was for the build.
        let src = r#"
fn manifest_dir() -> PathBuf {
    match std::env::var("CARGO_MANIFEST_DIR") {
        Ok(dir) => PathBuf::from(dir),
        Err(_) => PathBuf::from(env!("CARGO_MANIFEST_DIR")),
    }
}
fn workspace_root() -> PathBuf {
    manifest_dir().join("../..").canonicalize().expect("the workspace root")
}
fn copy_fixture(name: &str) {
    copy(workspace_root().join("tests/fixtures").join(name));
}
"#;
        let n = names(src.as_bytes(), false);
        assert_eq!(anchored(src), ["../../tests/fixtures"]);
        assert_eq!(n.ups, 0);
        // A function others can call says where it is itself.
        let src = r#"
pub fn manifest_dir() -> PathBuf {
    std::env::var("CARGO_MANIFEST_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(env!("CARGO_MANIFEST_DIR")))
}
pub fn configs() -> PathBuf {
    manifest_dir().join("../../fixtures/configs")
}
"#;
        assert_eq!(anchored(src), ["", "../../fixtures/configs"]);
        // One that does more with it is not: the path leaves in it, and what
        // calls it for the path raises that.
        let src = r#"
fn root() -> PathBuf {
    let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    find_root(dir)
}
fn fixtures() -> PathBuf {
    root().join("../..")
}
"#;
        let n = names(src.as_bytes(), false);
        assert_eq!(anchored(src), ["../.."]);
        assert_eq!(n.ups, 2);
    }

    #[test]
    fn a_returned_argument_does_not_reach_other_calls_of_the_same_helper() {
        let src = r#"
fn wrap(p: PathBuf) -> PathBuf { p }
fn fixture() -> PathBuf {
    wrap(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures"))
}
fn unrelated(temp: PathBuf) { wrap(temp).ancestors(); }
fn test() { fixture().parent(); }
"#;
        assert_eq!(anchored(src), ["tests"]);
    }

    #[test]
    fn only_a_function_that_is_called_with_the_path_raises_it() {
        // `place` is called next to a use of the location, with other things.
        let src = r#"
fn setup(dir: &Path, name: &str) {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let fixture = root.join(format!("fixtures/find/{name}"));
    copy(&fixture, dir);
    let exe = cargo_bin("echo");
    place(dir, &exe);
}
fn place(dir: &Path, exe: &Path) {
    dir.parent().and_then(|p| p.parent());
}
"#;
        assert_eq!(anchored(src), ["../../fixtures/find"]);
        // Called with a name that was given the path.
        let src = r#"
fn setup(dir: &Path, name: &str) {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let fixture = root.join(format!("fixtures/find/{name}"));
    let mut all = Vec::new();
    all.push(fixture);
    place(dir, &all);
}
fn place(dir: &Path, all: &[PathBuf]) {
    all[0].parent();
}
"#;
        assert_eq!(anchored(src), ["../../fixtures"]);
        // A name that a pattern binds can be the path.
        let src = r#"
fn setup(name: &str) {
    for dir in [PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures/find").join(name)] {
        place(&dir);
    }
}
fn place(dir: &Path) {
    dir.parent();
}
"#;
        assert_eq!(anchored(src), ["fixtures"]);
        // The parameters of a function that got the path hold it.
        let src = r#"
fn setup(name: &str) {
    check(&PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures/find").join(name), 1);
}
fn check(dir: &Path, depth: usize) {
    walk(dir);
}
fn walk(dir: &Path) {
    dir.parent();
}
"#;
        assert_eq!(anchored(src), ["fixtures"]);
    }

    #[test]
    fn text_that_goes_on_in_the_last_segment() {
        assert_eq!(
            anchored(r#"const F: &str = concat!(env!("CARGO_MANIFEST_DIR"), "-data/a.json");"#),
            [".."]
        );
    }

    #[test]
    fn manifest_format_keeps_complete_directories_before_a_capture() {
        assert_eq!(
            anchored(r#"fn f() { format!("{}/x", env!("CARGO_MANIFEST_DIR")); }"#),
            ["x"]
        );
        assert_eq!(
            anchored(
                r#"fn f() { format!("{}/../kit/fixtures/case-{id}", env!("CARGO_MANIFEST_DIR"),); }"#
            ),
            ["../kit/fixtures"]
        );
        assert_eq!(
            anchored(
                r#"fn f() { format!("{}/fixtures/{id}/../../other", env!("CARGO_MANIFEST_DIR")); }"#
            ),
            ["../.."]
        );
    }

    #[test]
    fn joins() {
        assert_eq!(join("", "a/b"), "a/b");
        assert_eq!(join("a/b", ".."), "a");
        assert_eq!(join("", "../.."), "../..");
        assert_eq!(join("..", "../x/./y/"), "../../x/y");
        assert_eq!(join("a", "../../b"), "../b");
    }

    #[test]
    fn independent_path_arguments_are_not_merged() {
        assert_eq!(
            shapes(r#"fn f() { copy("schemas/input.json", "cache/output.json"); }"#),
            ["schemas/input.json", "cache/output.json"]
        );
        assert_eq!(
            shapes(r#"fn f() { std::fs::copy("schemas/input.json", "cache/output.json"); }"#),
            ["schemas/input.json", "cache/output.json"]
        );
        assert_eq!(
            shapes(r#"fn f() { std::fs::rename("old/a.txt", "new/b.txt"); }"#),
            ["old/a.txt", "new/b.txt"]
        );
        assert_eq!(
            shapes(r#"fn f() { copy("fixtures", "out"); }"#),
            ["fixtures", "out"]
        );
        assert_eq!(
            shapes(r#"fn f() { join("src", "routes.rs"); }"#),
            ["src/routes.rs"]
        );
    }

    #[test]
    fn deeply_nested_path_expressions_do_not_overflow_stack() {
        // Parentheses beyond the nesting limit trigger conservative overflow
        // without overflowing the call stack.
        let depth = 10_000;
        let parens = format!(
            "// CARGO_MANIFEST_DIR\nfn f() {{ let _ = {}1{}; }}\n",
            "(".repeat(depth),
            ")".repeat(depth)
        );
        let n = names(parens.as_bytes(), false);
        assert!(n.overflow);

        // Deeply nested path constructors.
        let constructors = format!(
            "fn f() {{ let _ = {}env!(\"CARGO_MANIFEST_DIR\"){}; }}\n",
            "Path::new(".repeat(2_000),
            ")".repeat(2_000)
        );
        let n = names(constructors.as_bytes(), false);
        assert!(n.overflow);

        // Deeply nested `concat!`.
        let concats = format!(
            "fn f() {{ let _ = {}env!(\"CARGO_MANIFEST_DIR\"){}; }}\n",
            "concat!(".repeat(2_000),
            ", \"/a\")".repeat(2_000)
        );
        let n = names(concats.as_bytes(), false);
        assert!(n.overflow);

        // Overflow inside `#[cfg(test)]` only marks the test build's names.
        let in_test = format!(
            "fn prod() {{ let _ = \"schemas/job.json\"; }}\n#[cfg(test)]\nmod tests {{\nfn t() {{ \
             let _ = {}env!(\"CARGO_MANIFEST_DIR\"){}; }}\n}}\n",
            "(".repeat(100),
            ")".repeat(100)
        );
        let (always, tests) = names_by_build(in_test.as_bytes(), false);
        assert!(!always.overflow);
        assert!(tests.overflow);

        // Normal nesting within the limit still follows the path cleanly.
        let normal = r#"
fn f() {
    let p = (PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures"))).join("a");
    read(p);
}
"#;
        let n = names(normal.as_bytes(), false);
        assert!(!n.overflow);
        assert_eq!(anchored(normal), ["fixtures/a"]);
    }
}
