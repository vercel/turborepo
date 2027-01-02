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
    Anchored, Collector, EVERYTHING_BELOW, MAX_STRING, MAX_UPS, Names, RootHelper, RootHelpers,
    separates, ups_of, words,
};

pub use crate::equivalent::{Observer, runtime_equivalent, test_equivalent};
use crate::lexer::{Tok, TokKind, tokenize};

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

const MESSAGE_METHODS: &[&str] = &["expect", "expect_err", "context", "wrap_err"];

const REFERENCE_MACROS: &[&str] = &[
    "include",
    "include_str",
    "include_bytes",
    "env",
    "option_env",
    "cfg",
    "compile_error",
];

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

const JOIN_FNS: &[&str] = &["join", "join_component", "join_unix_path"];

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

const ERROR_CONTEXT_METHODS: &[&str] = &["context", "with_context", "wrap_err", "with_wrap_err"];

const TERMINAL_FS_SINKS: &[&str] = &[
    "read",
    "read_to_string",
    "copy",
    "open",
    "metadata",
    "symlink_metadata",
    "read_link",
];

const DIR_READ_SINKS: &[&str] = &["read_dir"];

const WORKSPACE_DIR: &str = "CARGO_WORKSPACE_DIR";

const MAX_EXPANDED_PATHS: usize = 64;
const MAX_EXPANDED_PATH_BYTES: usize = 4096;
const MAX_EXPANDED_TOTAL_BYTES: usize = 64 * 1024;
/// Cumulative bytes of paths and loop strings copied while following one file.
const MAX_FOLLOWED_BYTES: usize = 8 << 20;
/// Loop variables with known strings alive at once.
const MAX_LOOP_BINDINGS: usize = 256;

const LOCATION_ONLY: &[&str] = &[
    "std",
    "env",
    "var",
    "var_os",
    "option_env",
    "path",
    "ffi",
    "Path",
    "PathBuf",
    "String",
    "OsStr",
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
    "expect",
    "to_path_buf",
    "to_owned",
    "to_string",
    "canonicalize",
    "join",
    "join_component",
    "join_unix_path",
    "parent",
    "and_then",
    "filter",
    "is_empty",
    "context",
    "with_context",
    "wrap_err",
    "with_wrap_err",
    "format",
    "display",
    "as_path",
    "as_ref",
    "clone",
    "Ok",
    "Err",
    "Some",
    "None",
];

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

const HANDED_LOOKS: u8 = 3;

const NO_VALUES: &[&str] = &[
    "as", "async", "await", "break", "const", "continue", "crate", "dyn", "else", "false", "fn",
    "for", "if", "impl", "in", "let", "loop", "match", "move", "mut", "pub", "ref", "return",
    "static", "super", "true", "unsafe", "use", "where", "while", "bool", "char", "str", "u8",
    "u16", "u32", "u64", "u128", "usize", "i8", "i16", "i32", "i64", "i128", "isize", "f32", "f64",
];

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

pub(crate) fn names_and_helpers_by_build_of(
    src: &[u8],
    toks: &[Tok],
    test_file: bool,
) -> (Names, Names, RootHelpers) {
    let scan = Scan::new(src, toks);
    let parts = scan.parts();
    let tests = scan.test_only(test_file);
    let in_tests = |k: usize| tests.get(k).copied().unwrap_or(false);
    let helpers = scan.exported_helpers(&parts.followed, &parts.found, &in_tests);
    (
        scan.names_where(&parts, &|k| !in_tests(k), false),
        scan.names_where(&parts, &in_tests, test_file || has_tests(src)),
        helpers,
    )
}

pub(crate) fn names_by_build_of(src: &[u8], toks: &[Tok], test_file: bool) -> (Names, Names) {
    let (always, tests, _) = names_and_helpers_by_build_of(src, toks, test_file);
    (always, tests)
}

pub(crate) struct Parts {
    pub(crate) found: Found,
    pub(crate) followed: Followed,
}

struct Literal {
    value: String,
    path_arg: bool,
    line: u32,
    at: u32,
    tok: usize,
    group: usize,
    joined: bool,
}

#[derive(Default)]
pub(crate) struct Found {
    directories: Vec<(usize, Anchored)>,
    literals: Vec<Literal>,
    steps: Vec<(usize, u32)>,
    cwd: Vec<(usize, u32)>,
}

impl Found {
    fn steps_in(&self, from: usize, to: usize) -> u32 {
        self.steps
            .iter()
            .filter(|(at, _)| from <= *at && *at <= to)
            .fold(0u32, |sum, (_, n)| sum.saturating_add(*n))
            .min(MAX_UPS)
    }
}

pub(crate) struct Use {
    pub(crate) tok: usize,
    pub(crate) end: usize,
    pub(crate) rel: String,
    pub(crate) from_external: bool,
    pub(crate) terminal_fs: bool,
    pub(crate) dir_read: bool,
}

pub(crate) struct ExportedHelper {
    pub(crate) name: String,
    pub(crate) rel: String,
    pub(crate) tok: usize,
    pub(crate) from_external: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct ExternalBinding<'a> {
    /// Local bare identifier (if imported into scope, e.g. `workspace_root` or
    /// an alias).
    pub(crate) bare: Option<&'a str>,
    /// Path prefix + function name matchers, e.g. `("crate", "workspace_root")`
    /// or `("turborepo_testkit", "workspace_root")`.
    pub(crate) qualified_roots: &'a [&'a str],
    pub(crate) fn_name: &'a str,
    pub(crate) rel: &'a str,
}

const MAX_PATH_DEPTH: usize = 16;

pub(crate) struct Followed {
    pub(crate) uses: Vec<Use>,
    pub(crate) used: Vec<bool>,
    pub(crate) sites: Vec<usize>,
    pub(crate) functions: Vec<Function>,
    pub(crate) modules: Option<Modules>,
    pub(crate) overflow: Vec<usize>,
    /// Following stopped at [`MAX_FOLLOWED_BYTES`]; later uses are unknown.
    pub(crate) exhausted: bool,
    pub(crate) exported_helpers: Vec<ExportedHelper>,
}

enum PathMatch {
    None,
    Paths(Vec<String>, bool, usize, bool),
    Overflow,
}

enum MovedMatch {
    None,
    Moved(Vec<String>, Option<usize>, usize),
    Overflow,
}

enum PathFrame {
    Group(usize),
    Concat(usize),
}

pub(crate) const FILE: u32 = u32::MAX;

const NEAR: usize = 1 << 14;

pub(crate) struct Modules {
    ranges: Vec<(usize, usize)>,
    pub(crate) of: Vec<u32>,
    children_elsewhere: Vec<bool>,
    file_children_elsewhere: bool,
}

impl Modules {
    pub(crate) fn range(&self, module: u32) -> (usize, usize) {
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

pub(crate) struct Function {
    pub(crate) name: String,
    pub(crate) at: usize,
    pub(crate) parameters: usize,
    pub(crate) open: usize,
    pub(crate) close: usize,
    pub(crate) no_parameters: bool,
    pub(crate) returns: bool,
}

type TupleRows = Vec<Vec<Option<String>>>;
type ForLoopBindings = (Vec<(String, Vec<String>)>, usize, usize);

#[derive(Default)]
struct Bindings<'e> {
    items: HashMap<String, (String, bool)>,
    locals: Vec<(String, Vec<String>, bool, usize)>,
    returns: HashMap<String, (String, bool)>,
    const_strings: HashMap<String, String>,
    string_lists: Vec<(String, Vec<String>, usize)>,
    tuple_lists: Vec<(String, TupleRows, usize)>,
    loop_strings: Vec<(String, Vec<String>, usize)>,
    external: &'e [ExternalBinding<'e>],
    followed_bytes: std::cell::Cell<usize>,
}

impl<'e> Bindings<'e> {
    /// Charge copies of list entries against [`MAX_FOLLOWED_BYTES`].
    fn charge(&self, lens: impl Iterator<Item = usize>) -> bool {
        let mut total = self.followed_bytes.get();
        let within = charge_bytes(&mut total, lens);
        self.followed_bytes.set(total);
        within
    }

    fn get(&self, name: &str) -> Option<(Vec<String>, bool)> {
        if let Some(l) = self.locals.iter().rev().find(|l| l.0 == name) {
            return Some((l.1.clone(), l.2));
        }
        self.items
            .get(name)
            .map(|(rel, ext)| (vec![rel.clone()], *ext))
    }

    fn get_loop_strings(&self, name: &str) -> Option<&[String]> {
        self.loop_strings
            .iter()
            .rev()
            .find(|l| l.0 == name)
            .map(|l| l.1.as_slice())
    }

    fn get_string_list(&self, name: &str) -> Option<&[String]> {
        self.string_lists
            .iter()
            .rev()
            .find(|l| l.0 == name)
            .map(|l| l.1.as_slice())
    }

    fn get_tuple_list(&self, name: &str) -> Option<&[Vec<Option<String>>]> {
        self.tuple_lists
            .iter()
            .rev()
            .find(|l| l.0 == name)
            .map(|l| l.1.as_slice())
    }
}

#[derive(Copy, Clone, PartialEq, Eq)]
enum Role {
    Plain,
    Path,
    Silent,
}

struct Group {
    open: usize,
    role: Role,
    in_macro: bool,
    in_attribute: bool,
}

pub(crate) struct Scan<'a> {
    pub(crate) src: &'a [u8],
    pub(crate) toks: &'a [Tok],
    mates: Vec<Option<usize>>,
    lines: Vec<u32>,
}

impl<'a> Scan<'a> {
    pub(crate) fn new(src: &'a [u8], toks: &'a [Tok]) -> Self {
        let mates = crate::lexer::BRACKETS
            .mates(toks.len(), |i| toks[i].kind)
            .unwrap_or_else(|| vec![None; toks.len()]);
        Scan {
            src,
            toks,
            mates,
            lines: memchr::memchr_iter(b'\n', src).map(|i| i as u32).collect(),
        }
    }

    fn parts(&self) -> Parts {
        let followed = self.follow();
        let found = self.strings(&followed.used);
        Parts { found, followed }
    }

    pub(crate) fn parts_with_external(&self, external: &[ExternalBinding<'_>]) -> Parts {
        let followed = self.follow_with_external(external);
        let found = self.strings(&followed.used);
        Parts { found, followed }
    }

    fn exported_helpers(
        &self,
        followed: &Followed,
        _found: &Found,
        in_tests: &dyn Fn(usize) -> bool,
    ) -> RootHelpers {
        let mut helpers = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for h in &followed.exported_helpers {
            let test_only = in_tests(h.tok);
            let line = self.toks.get(h.tok).map_or(0, |t| self.line(t.start));
            if line > 0 && seen.insert((h.name.clone(), test_only)) {
                helpers.push(RootHelper {
                    name: h.name.as_str().into(),
                    rel: h.rel.as_str().into(),
                    line,
                    test_only,
                });
            }
        }
        RootHelpers { helpers }
    }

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
        names.ups = parts.found.steps_in(0, self.toks.len());
        names.anchored = self.entries(&parts.followed, &parts.found, has);
        names.anchored.extend(
            parts
                .found
                .directories
                .iter()
                .filter(|(i, _)| has(*i))
                .map(|(_, a)| a.clone()),
        );
        names.cwd = parts
            .found
            .cwd
            .iter()
            .find(|(at, _)| has(*at))
            .map(|(_, line)| *line)
            .or_else(|| tests.then_some(1));
        names.overflow |=
            parts.followed.exhausted || parts.followed.overflow.iter().any(|&at| has(at));
        names
    }

    pub(crate) fn test_only(&self, all: bool) -> Vec<bool> {
        let n = self.toks.len();
        let cfg_test = |open: usize| {
            self.ident(open + 1) == Some("cfg")
                && self.punct(open + 2, b'(')
                && ((self.ident(open + 3) == Some("test") && self.punct(open + 4, b')'))
                    || (self.ident(open + 3) == Some("all")
                        && self.punct(open + 4, b'(')
                        && self.ident(open + 5) == Some("test")))
        };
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

    pub(crate) fn line(&self, at: u32) -> u32 {
        self.lines.partition_point(|&nl| nl < at) as u32 + 1
    }

    pub(crate) fn punct(&self, i: usize, b: u8) -> bool {
        self.toks.get(i).is_some_and(|t| t.is_punct(b))
    }

    pub(crate) fn ident(&self, i: usize) -> Option<&str> {
        let t = self.toks.get(i)?;
        matches!(t.kind, TokKind::Ident | TokKind::RawIdent)
            .then(|| std::str::from_utf8(t.bytes(self.src)).ok())
            .flatten()
    }

    pub(crate) fn is_str(&self, i: usize) -> bool {
        self.toks
            .get(i)
            .is_some_and(|t| matches!(t.kind, TokKind::Str(_)))
    }

    pub(crate) fn text(&self, i: usize) -> Option<String> {
        self.toks
            .get(i)
            .and_then(|t| t.text(self.src))
            .map(|s| s.into_owned())
    }

    pub(crate) fn matching(&self, open: usize) -> usize {
        self.mates
            .get(open)
            .copied()
            .flatten()
            .unwrap_or_else(|| self.toks.len().saturating_sub(1))
    }

    fn qualified(&self, i: usize) -> bool {
        i > 0 && (self.punct(i - 1, b':') || self.punct(i - 1, b'.'))
    }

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

    fn simple_const_paths(&self) -> std::collections::HashMap<String, String> {
        let mut out = std::collections::HashMap::new();
        for i in 0..self.toks.len() {
            if !matches!(self.ident(i), Some("const" | "static")) {
                continue;
            }
            let Some((name, start)) = self.binding(i) else {
                continue;
            };
            let limit = (start + 64).min(self.toks.len());
            let mut depth = 0usize;
            let mut end = None;
            for k in start..limit {
                match self.toks[k].kind {
                    TokKind::Punct(b'(' | b'[' | b'{') => depth += 1,
                    TokKind::Punct(b')' | b']' | b'}') => {
                        if depth == 0 {
                            break;
                        }
                        depth -= 1;
                    }
                    TokKind::Punct(b';') if depth == 0 => {
                        end = Some(k);
                        break;
                    }
                    _ => {}
                }
            }
            let Some(end) = end else {
                continue;
            };
            let mut at = start;
            while self.punct(at, b'&') {
                at += 1;
            }
            let value = if end == at + 1
                && self
                    .toks
                    .get(at)
                    .is_some_and(|t| matches!(t.kind, TokKind::Str(_)))
            {
                self.text(at)
            } else if self.ident(at) == Some("concat")
                && self.punct(at + 1, b'!')
                && self.punct(at + 2, b'(')
                && self.matching(at + 2) + 1 == end
            {
                let close = self.matching(at + 2);
                let mut value = String::new();
                let mut expect_literal = true;
                let mut ok = true;
                for k in at + 3..close {
                    if expect_literal {
                        if matches!(self.toks[k].kind, TokKind::Str(_)) {
                            let Some(text) = self.text(k) else {
                                ok = false;
                                break;
                            };
                            value.push_str(&text);
                            expect_literal = false;
                        } else {
                            ok = false;
                            break;
                        }
                    } else if self.punct(k, b',') {
                        expect_literal = true;
                    } else {
                        ok = false;
                        break;
                    }
                }
                (ok && !expect_literal).then_some(value)
            } else {
                None
            };
            if let Some(value) = value
                && !value.is_empty()
                && value.len() <= MAX_STRING
            {
                out.insert(name, value);
            }
        }
        out
    }

    fn strings(&self, used: &[bool]) -> Found {
        let mut out = Found::default();
        let constants = self.simple_const_paths();
        // A wrapper around read_dir can receive a single path component.
        // Treat literals at its call sites like direct read_dir arguments.
        let reads: Vec<_> = self
            .toks
            .iter()
            .enumerate()
            .filter_map(|(i, token)| {
                (token.is_ident(self.src, "read_dir") && self.punct(i + 1, b'(')).then_some(i)
            })
            .collect();
        let mut readers = std::collections::HashSet::new();
        if !reads.is_empty() {
            for function in self.functions() {
                let first = reads.partition_point(|&i| i <= function.open);
                if !function.no_parameters && reads.get(first).is_some_and(|&i| i < function.close)
                {
                    readers.insert(function.name);
                }
            }
        }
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
                    if let Some(value) = constants.get(name)
                        && !self.compared(i)
                        && groups.last().is_some_and(|g| {
                            self.callee(g.open).is_some_and(|(callee, is_macro, _)| {
                                !is_macro && (callee == "read_dir" || readers.contains(callee))
                            })
                        })
                    {
                        out.directories.push((
                            i,
                            Anchored {
                                cwd: true,
                                line: self.line(t.start),
                                rel: join("", value).into(),
                                pattern: EVERYTHING_BELOW.into(),
                                conditional: false,
                                raised: false,
                            },
                        ));
                    }
                    let called = (i > 0
                        && self.punct(i - 1, b'.')
                        && self.punct(i + 1, b'(')
                        && self.punct(i + 2, b')'))
                        || (i > 1 && self.punct(i - 1, b':') && self.punct(i - 2, b':'));
                    match name {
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
                    if matches!(value.as_str(), "." | "./")
                        && !self.compared(i)
                        && !group.is_some_and(|g| {
                            self.callee(g.open).is_some_and(|(name, _, _)| {
                                TEXT_TESTS.contains(&name)
                                    || JOIN_FNS.contains(&name)
                                    || name == "push"
                            })
                        })
                    {
                        out.cwd.push((i, self.line(t.start)));
                    }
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
                    if !value.is_empty()
                        && value.len() <= MAX_STRING
                        && !value.starts_with('/')
                        && group.is_some_and(|g| {
                            self.callee(g.open).is_some_and(|(name, is_macro, _)| {
                                !is_macro && (name == "read_dir" || readers.contains(name))
                            })
                        })
                    {
                        out.directories.push((
                            i,
                            Anchored {
                                cwd: true,
                                line: self.line(t.start),
                                rel: join("", &value).into(),
                                pattern: EVERYTHING_BELOW.into(),
                                conditional: false,
                                raised: false,
                            },
                        ));
                    }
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

    fn compared(&self, i: usize) -> bool {
        let equals =
            |k: usize| self.punct(k + 1, b'=') && (self.punct(k, b'=') || self.punct(k, b'!'));
        (self.punct(i + 1, b'=') && self.punct(i + 2, b'>'))
            || self.punct(i + 1, b'|')
            || (i > 0 && self.punct(i - 1, b'|'))
            || equals(i + 1)
            || (i > 1 && equals(i - 2))
    }

    fn repeated_parent(&self, i: usize) -> bool {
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
        for k in (i.saturating_sub(256)..i - 2).rev() {
            if self.punct(k, b'}') {
                closed += 1;
            }
            if closed > 0 {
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

    fn only_argument(&self, i: usize, open: usize) -> bool {
        open.checked_add(1) == Some(i) && self.punct(i + 1, b')')
    }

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
            return joins && (last.tok + 1..i).all(|k| self.punct(k, b',') || self.punct(k, b'&'));
        }
        last.joined
            && self.only_argument(i, open)
            && open == last.tok + 4
            && self.punct(last.tok + 2, b'.')
            && self
                .ident(last.tok + 3)
                .is_some_and(|name| JOIN_FNS.contains(&name))
    }

    fn modules(&self) -> Modules {
        let n = self.toks.len();
        let mut out = Modules {
            ranges: Vec::new(),
            of: vec![FILE; n],
            children_elsewhere: Vec::new(),
            file_children_elsewhere: false,
        };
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

    fn functions(&self) -> Vec<Function> {
        let mut out = Vec::new();
        for i in 0..self.toks.len() {
            if self.ident(i) != Some("fn") {
                continue;
            }
            let Some(name) = self.ident(i + 1) else {
                continue;
            };
            let limit = (i + 66).min(self.toks.len());
            let Some(parameters) = (i + 2..limit)
                .take_while(|&k| !self.punct(k, b'{') && !self.punct(k, b';'))
                .find(|&k| self.punct(k, b'('))
            else {
                continue;
            };
            let end = self.matching(parameters);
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

    fn follow(&self) -> Followed {
        self.follow_with_external(&[])
    }

    pub(crate) fn follow_with_external(&self, external: &[ExternalBinding<'_>]) -> Followed {
        let mut out = Followed {
            uses: Vec::new(),
            used: vec![false; self.toks.len()],
            sites: Vec::new(),
            functions: Vec::new(),
            modules: None,
            overflow: Vec::new(),
            exhausted: false,
            exported_helpers: Vec::new(),
        };
        let has_anchor = ANCHORS
            .iter()
            .any(|a| memchr::memmem::find(self.src, a).is_some())
            || external.iter().any(|e| {
                memchr::memmem::find(self.src, e.fn_name.as_bytes()).is_some()
                    || e.bare
                        .is_some_and(|b| memchr::memmem::find(self.src, b.as_bytes()).is_some())
            });
        if !has_anchor {
            return out;
        }
        let functions = self.functions();
        let modules = self.modules();
        let mut cx = Bindings {
            external,
            ..Bindings::default()
        };
        let mut followed_bytes = 0usize;
        for i in 0..self.toks.len() {
            if out.exhausted {
                break;
            }
            if matches!(self.ident(i), Some("const" | "static"))
                && let Some((name, start)) = self.binding(i)
            {
                if self.is_str(start)
                    && self.punct(start + 1, b';')
                    && let Some(text) = self.text(start)
                {
                    cx.const_strings.insert(name, text);
                    continue;
                }
                if let Some((strings, end)) = self.parse_string_list(start)
                    && self.punct(end, b';')
                {
                    cx.string_lists.push((name, strings, usize::MAX));
                    continue;
                }
                if let Some((tuples, end)) = self.parse_tuple_list(start)
                    && self.punct(end, b';')
                {
                    cx.tuple_lists.push((name, tuples, usize::MAX));
                    continue;
                }
                match self.path(start, &cx, &mut Vec::new()) {
                    PathMatch::Paths(rels, true, end, from_ext)
                        if rels.len() == 1 && self.punct(end, b';') =>
                    {
                        out.exhausted |= !charge_followed(&mut followed_bytes, &rels);
                        cx.items.insert(name, (rels[0].clone(), from_ext));
                    }
                    PathMatch::Overflow => out.overflow.push(start),
                    _ => {}
                }
            }
        }
        let mut named: HashMap<&str, u32> = HashMap::new();
        for f in functions.iter().filter(|f| f.no_parameters) {
            *named.entry(f.name.as_str()).or_default() += 1;
        }
        let candidates: Vec<&Function> = functions
            .iter()
            .filter(|f| f.no_parameters && named.get(f.name.as_str()) == Some(&1))
            .collect();
        let mut spelled: HashMap<usize, &Function> = HashMap::new();
        let mut return_toks: HashMap<String, usize> = HashMap::new();
        for f in &candidates {
            if f.returns
                && !cx.returns.contains_key(&f.name)
                && !out.exhausted
                && let Some((rel, from_ext, anchor_tok)) = self.pure_location_helper(f, &cx)
            {
                out.exhausted |= !charge_followed(&mut followed_bytes, std::slice::from_ref(&rel));
                cx.returns.insert(f.name.clone(), (rel, from_ext));
                return_toks.insert(f.name.clone(), anchor_tok);
                spelled.insert(f.close, f);
            }
        }
        for _ in 0..4 {
            let mut added = false;
            for f in &candidates {
                if out.exhausted {
                    break;
                }
                if !cx.returns.contains_key(&f.name) {
                    match self.path(f.open + 1, &cx, &mut Vec::new()) {
                        PathMatch::Paths(rels, true, end, from_ext)
                            if rels.len() == 1 && end == f.close =>
                        {
                            out.exhausted |= !charge_followed(&mut followed_bytes, &rels);
                            cx.returns
                                .insert(f.name.clone(), (rels[0].clone(), from_ext));
                            return_toks.insert(f.name.clone(), f.open + 1);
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
        let mut occurrences: HashMap<&str, Vec<usize>> = HashMap::new();
        if !cx.returns.is_empty() {
            for i in 0..self.toks.len() {
                if let Some((name, _)) = self.ident(i).and_then(|w| cx.returns.get_key_value(w)) {
                    occurrences.entry(name.as_str()).or_default().push(i);
                }
            }
        }
        for f in &candidates {
            if let Some((rel, from_ext)) = cx.returns.get(&f.name)
                && self.is_pub(f.at)
            {
                out.exported_helpers.push(ExportedHelper {
                    name: f.name.clone(),
                    rel: rel.clone(),
                    tok: return_toks.get(&f.name).copied().unwrap_or(f.at),
                    from_external: *from_ext,
                });
            }
        }
        let bodies: HashMap<usize, &Function> = functions.iter().map(|f| (f.open, f)).collect();
        let mut ends: Vec<usize> = Vec::new();
        let mut i = 0;
        while i < self.toks.len() && !out.exhausted {
            while let Some(&end) = ends.last()
                && i > end
            {
                ends.pop();
                cx.locals.retain(|l| l.3 != end);
                cx.string_lists.retain(|l| l.2 != end);
                cx.tuple_lists.retain(|l| l.2 != end);
                cx.loop_strings.retain(|l| l.2 != end);
            }
            if let Some(f) = bodies.get(&i) {
                ends.push(f.close);
            }
            let for_loop = if self.ident(i) == Some("for") {
                cx.followed_bytes.set(followed_bytes);
                let parsed = self.parse_for_loop(i, &cx);
                followed_bytes = cx.followed_bytes.get();
                if followed_bytes > MAX_FOLLOWED_BYTES {
                    out.exhausted = true;
                    break;
                }
                parsed
            } else {
                None
            };
            if let Some((loop_bindings, open, close)) = for_loop {
                if cx.loop_strings.len().saturating_add(loop_bindings.len()) > MAX_LOOP_BINDINGS {
                    out.exhausted = true;
                    break;
                }
                if ends.last().copied() != Some(close) {
                    ends.push(close);
                }
                // Linear in the number of bindings: a tuple pattern may be
                // arbitrarily wide.
                let assigned = self.assigned_in(open, close);
                let mut seen = std::collections::HashSet::new();
                let mut bound: Vec<_> = loop_bindings
                    .into_iter()
                    .rev()
                    .filter(|(var, _)| !assigned.contains(var.as_str()) && seen.insert(var.clone()))
                    .collect();
                bound.reverse();
                if !seen.is_empty() {
                    cx.loop_strings
                        .retain(|l| !(l.2 == close && seen.contains(&l.0)));
                }
                cx.loop_strings.extend(
                    bound
                        .into_iter()
                        .map(|(var, strings)| (var, strings, close)),
                );
                i = open + 1;
                continue;
            }
            let binding = self.binding(i);
            let local = binding.is_some() && self.ident(i) == Some("let");
            let around = ends.last().copied().unwrap_or(usize::MAX);
            let start = binding.as_ref().map_or(i, |b| b.1);
            if binding.is_none()
                && (self.qualified(start)
                    || (self.punct(start, b'(')
                        && start > 0
                        && self.ident(start - 1).is_some_and(|w| {
                            !matches!(w, "return" | "match" | "if" | "while" | "in" | "else")
                        })))
            {
                i += 1;
                continue;
            }
            if local && let Some((name, _)) = &binding {
                cx.locals.retain(|l| !(l.0 == *name && l.3 == around));
                cx.string_lists.retain(|l| !(l.0 == *name && l.2 == around));
                cx.tuple_lists.retain(|l| !(l.0 == *name && l.2 == around));
                if around.saturating_sub(start) <= NEAR && !self.assigned(name, start, around) {
                    if let Some((strings, end)) = self.parse_string_list(start)
                        && self.punct(end, b';')
                    {
                        cx.string_lists.push((name.clone(), strings, around));
                        i = end + 1;
                        continue;
                    }
                    if let Some((tuples, end)) = self.parse_tuple_list(start)
                        && self.punct(end, b';')
                    {
                        cx.tuple_lists.push((name.clone(), tuples, around));
                        i = end + 1;
                        continue;
                    }
                }
            }
            match self.moved(i, &cx) {
                MovedMatch::Moved(rels, argument, end) => {
                    if let Some(l) = self
                        .ident(i)
                        .and_then(|name| cx.locals.iter_mut().rev().find(|l| l.0 == name))
                    {
                        l.1 = rels;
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
                MovedMatch::Overflow => {
                    out.overflow.push(i);
                    i += 1;
                    continue;
                }
                MovedMatch::None => {}
            }
            let mut used = Vec::new();
            let (mut rels, exact, end, from_ext) = match self.path(start, &cx, &mut used) {
                PathMatch::Paths(rels, exact, end, from_ext) => (rels, exact, end, from_ext),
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
            if !charge_followed(&mut followed_bytes, &rels) {
                out.exhausted = true;
                break;
            }
            for k in used {
                if let Some(u) = out.used.get_mut(k) {
                    *u = true;
                }
            }
            out.sites.push(start);
            let mut leaves = true;
            if local
                && exact
                && self.punct(end, b';')
                && let Some((name, _)) = &binding
                && around.saturating_sub(end) <= NEAR
                && !self.assigned(name, end, around)
            {
                if self.popped_in_a_loop(name, end, around) {
                    for rel in &mut rels {
                        *rel = join(rel, &"../".repeat(MAX_UPS as usize));
                    }
                } else {
                    leaves = self.captured(name, end, around);
                    cx.locals
                        .push((name.clone(), rels.clone(), from_ext, around));
                }
            } else if let Some(f) = start.checked_sub(1).and_then(|open| bodies.get(&open))
                && exact
                && end == f.close
                && cx.returns.contains_key(&f.name)
            {
                leaves = !self.private(f, &modules, occurrences.get(f.name.as_str()));
            } else if let Some(f) = ends.last().and_then(|close| spelled.get(close)) {
                leaves = !self.private(f, &modules, occurrences.get(f.name.as_str()));
            }
            if leaves {
                let (terminal_fs, dir_read) = if exact {
                    self.fs_sink_kind(start, end)
                } else {
                    (false, false)
                };
                for rel in rels {
                    out.uses.push(Use {
                        tok: start,
                        end,
                        rel,
                        from_external: from_ext,
                        terminal_fs,
                        dir_read,
                    });
                }
            }
            i = end.max(i + 1);
        }
        // Only export a helper for producer-side suppression if no other use in
        // this same file emits the same `rel` (since `Names` deduplicates
        // anchored directories per `(rel, pattern)` keeping only the first line).
        if out.exhausted {
            out.overflow.push(i.min(self.toks.len().saturating_sub(1)));
            out.exported_helpers.clear();
        }
        out.exported_helpers
            .retain(|h| !out.uses.iter().any(|u| u.tok != h.tok && u.rel == h.rel));
        drop(bodies);
        drop(occurrences);
        drop(spelled);
        drop(candidates);
        out.functions = functions;
        out.modules = Some(modules);
        out
    }

    fn pure_location_helper(
        &self,
        f: &Function,
        cx: &Bindings<'_>,
    ) -> Option<(String, bool, usize)> {
        let mut found_path: Option<(String, bool, usize)> = None;
        let mut k = f.open + 1;
        while k < f.close {
            match self.toks[k].kind {
                TokKind::Ident => {
                    let word = self.ident(k)?;
                    if ERROR_CONTEXT_METHODS.contains(&word)
                        && k > f.open + 1
                        && self.punct(k - 1, b'.')
                        && self.punct(k + 1, b'(')
                    {
                        k = self.matching(k + 1) + 1;
                        continue;
                    }
                    if word == "expect"
                        && k > f.open + 1
                        && self.punct(k - 1, b'.')
                        && self.punct(k + 1, b'(')
                    {
                        k = self.matching(k + 1) + 1;
                        continue;
                    }
                    if let PathMatch::Paths(rels, true, end, from_ext) =
                        self.path(k, cx, &mut Vec::new())
                        && rels.len() == 1
                    {
                        if let Some((prev, prev_ext, _)) = &mut found_path {
                            if prev != &rels[0] {
                                return None;
                            }
                            *prev_ext |= from_ext;
                        } else {
                            found_path = Some((rels[0].clone(), from_ext, k));
                        }
                        k = end.max(k + 1);
                        continue;
                    }
                    let called = self.punct(k + 1, b'(')
                        || self.punct(k + 1, b'!')
                        || (self.punct(k + 1, b':') && self.punct(k + 2, b':'))
                        || (k > 0 && self.punct(k - 1, b'.'));
                    if called && !LOCATION_ONLY.contains(&word) && !cx.returns.contains_key(word) {
                        return None;
                    }
                }
                TokKind::Str(_) => {
                    let text = self.text(k)?;
                    if text != MANIFEST_DIR && text != WORKSPACE_DIR {
                        return None;
                    }
                }
                _ => {}
            }
            k += 1;
        }
        found_path
    }

    fn fs_sink_kind(&self, start: usize, end: usize) -> (bool, bool) {
        if !(self.punct(end, b')') || self.punct(end, b',')) {
            return (false, false);
        }
        let mut at = start;
        while at > 0 && self.punct(at - 1, b'&') {
            at -= 1;
        }
        if at == 0 || !self.punct(at - 1, b'(') {
            return (false, false);
        }
        let open = at - 1;
        if open == 0 {
            return (false, false);
        }
        let Some(callee) = self.ident(open - 1) else {
            return (false, false);
        };
        let is_fs_or_file = open >= 4
            && self.punct(open - 2, b':')
            && self.punct(open - 3, b':')
            && matches!(self.ident(open - 4), Some("fs" | "File"));
        if !is_fs_or_file {
            return (false, false);
        }
        if DIR_READ_SINKS.contains(&callee) {
            (true, true)
        } else if TERMINAL_FS_SINKS.contains(&callee) {
            (true, false)
        } else {
            (false, false)
        }
    }

    fn parse_string_list(&self, mut start: usize) -> Option<(Vec<String>, usize)> {
        while self.punct(start, b'&') {
            start += 1;
        }
        if !self.punct(start, b'[') {
            return None;
        }
        let close = self.matching(start);
        if close <= start + 1 {
            return None;
        }
        let mut items = Vec::new();
        let mut k = start + 1;
        while k < close {
            if !self.is_str(k) {
                return None;
            }
            let text = self.text(k)?;
            if text.starts_with('/') {
                return None;
            }
            items.push(text);
            if items.len() > MAX_EXPANDED_PATHS {
                return None;
            }
            k += 1;
            if k < close {
                if !self.punct(k, b',') {
                    return None;
                }
                k += 1;
            }
        }
        (!items.is_empty()).then_some((items, close + 1))
    }

    fn parse_tuple_list(&self, mut start: usize) -> Option<(Vec<Vec<Option<String>>>, usize)> {
        while self.punct(start, b'&') {
            start += 1;
        }
        if !self.punct(start, b'[') {
            return None;
        }
        let close = self.matching(start);
        if close <= start + 1 {
            return None;
        }
        let mut rows: Vec<Vec<Option<String>>> = Vec::new();
        let mut k = start + 1;
        while k < close {
            if !self.punct(k, b'(') {
                return None;
            }
            let tclose = self.matching(k);
            if tclose >= close {
                return None;
            }
            let mut cols: Vec<Option<String>> = Vec::new();
            let mut slot = k + 1;
            while slot < tclose {
                let mut depth = 0usize;
                let mut next = slot;
                while next < tclose {
                    match self.toks[next].kind {
                        TokKind::Punct(b'(' | b'[' | b'{') => depth += 1,
                        TokKind::Punct(b')' | b']' | b'}') => depth = depth.saturating_sub(1),
                        TokKind::Punct(b',') if depth == 0 => break,
                        _ => {}
                    }
                    next += 1;
                }
                let val = if next == slot + 1 && self.is_str(slot) {
                    self.text(slot).filter(|s| !s.starts_with('/'))
                } else {
                    None
                };
                cols.push(val);
                slot = if next < tclose { next + 1 } else { tclose };
            }
            if cols.is_empty() {
                return None;
            }
            if let Some(first) = rows.first()
                && first.len() != cols.len()
            {
                return None;
            }
            rows.push(cols);
            if rows.len() > MAX_EXPANDED_PATHS {
                return None;
            }
            k = tclose + 1;
            if k < close {
                if !self.punct(k, b',') {
                    return None;
                }
                k += 1;
            }
        }
        (!rows.is_empty()).then_some((rows, close + 1))
    }

    fn parse_for_loop(&self, for_tok: usize, cx: &Bindings<'_>) -> Option<ForLoopBindings> {
        let mut pat_start = for_tok + 1;
        while self.punct(pat_start, b'&') {
            pat_start += 1;
        }
        enum Pat {
            Single(String),
            Tuple(Vec<Option<String>>),
        }
        let (pat, after_pat) = if self.punct(pat_start, b'(') {
            let pclose = self.matching(pat_start);
            let mut vars = Vec::new();
            let mut k = pat_start + 1;
            while k < pclose {
                while self.punct(k, b'&') || self.ident(k) == Some("mut") {
                    k += 1;
                }
                let name = self.ident(k)?;
                vars.push((name != "_").then(|| name.to_owned()));
                k += 1;
                if k < pclose {
                    if !self.punct(k, b',') {
                        return None;
                    }
                    k += 1;
                }
            }
            (Pat::Tuple(vars), pclose + 1)
        } else {
            if self.ident(pat_start) == Some("mut") {
                pat_start += 1;
            }
            let name = self.ident(pat_start)?;
            if name == "_" {
                return None;
            }
            (Pat::Single(name.to_owned()), pat_start + 1)
        };
        if self.ident(after_pat) != Some("in") {
            return None;
        }
        let iter_start = after_pat + 1;
        match pat {
            Pat::Single(var) => {
                if let Some((strings, after_iter)) = self.parse_string_list(iter_start)
                    && self.punct(after_iter, b'{')
                {
                    let close = self.matching(after_iter);
                    return Some((vec![(var, strings)], after_iter, close));
                }
                let (ident_name, open) = self.for_iter_ident(iter_start)?;
                let strings = cx.get_string_list(ident_name)?;
                if !cx.charge(strings.iter().map(String::len)) {
                    return None;
                }
                let strings = strings.to_vec();
                let close = self.matching(open);
                Some((vec![(var, strings)], open, close))
            }
            Pat::Tuple(vars) => {
                let (tuples, open) = if let Some((tuples, after_iter)) =
                    self.parse_tuple_list(iter_start)
                    && self.punct(after_iter, b'{')
                {
                    (tuples, after_iter)
                } else {
                    let (ident_name, open) = self.for_iter_ident(iter_start)?;
                    let tuples = cx.get_tuple_list(ident_name)?;
                    let lens = tuples
                        .iter()
                        .flatten()
                        .map(|s| s.as_ref().map_or(0, String::len));
                    if !cx.charge(lens) {
                        return None;
                    }
                    (tuples.to_vec(), open)
                };
                if tuples.first().map(Vec::len) != Some(vars.len()) {
                    return None;
                }
                let mut bound = Vec::new();
                for (col, maybe_var) in vars.into_iter().enumerate() {
                    let Some(var) = maybe_var else {
                        continue;
                    };
                    let mut col_strings = Vec::with_capacity(tuples.len());
                    let mut all_str = true;
                    for row in &tuples {
                        if let Some(s) = &row[col] {
                            col_strings.push(s.clone());
                        } else {
                            all_str = false;
                            break;
                        }
                    }
                    if all_str && !col_strings.is_empty() {
                        bound.push((var, col_strings));
                    }
                }
                let close = self.matching(open);
                (!bound.is_empty()).then_some((bound, open, close))
            }
        }
    }

    fn for_iter_ident(&self, mut at: usize) -> Option<(&str, usize)> {
        while self.punct(at, b'&') {
            at += 1;
        }
        let name = self.ident(at)?;
        let mut next = at + 1;
        if self.punct(next, b'.')
            && matches!(self.ident(next + 1), Some("iter" | "into_iter"))
            && self.punct(next + 2, b'(')
            && self.punct(next + 3, b')')
        {
            next += 4;
        }
        self.punct(next, b'{').then_some((name, next))
    }

    fn moved(&self, i: usize, cx: &Bindings<'_>) -> MovedMatch {
        if cx.locals.is_empty() {
            return MovedMatch::None;
        }
        let Some(name) = self.ident(i) else {
            return MovedMatch::None;
        };
        if self.qualified(i) || !self.punct(i + 1, b'.') || !self.punct(i + 3, b'(') {
            return MovedMatch::None;
        }
        let Some(rels) = cx.locals.iter().rev().find(|l| l.0 == name).map(|l| &l.1) else {
            return MovedMatch::None;
        };
        match self.ident(i + 2) {
            Some("pop") if self.punct(i + 4, b')') => {
                let mut next = rels.clone();
                if !try_join_all(&mut next, "..") {
                    return MovedMatch::Overflow;
                }
                MovedMatch::Moved(next, None, i + 5)
            }
            Some("push") if self.is_str(i + 4) && self.punct(i + 5, b')') => {
                let Some(segment) = self.text(i + 4) else {
                    return MovedMatch::None;
                };
                if segment.starts_with('/') {
                    return MovedMatch::None;
                }
                let mut next = rels.clone();
                if !try_join_all(&mut next, &segment) {
                    return MovedMatch::Overflow;
                }
                MovedMatch::Moved(next, Some(i + 4), i + 6)
            }
            _ => MovedMatch::None,
        }
    }

    /// Every name for which [`Self::assigned`] holds in `from..=to`.
    fn assigned_in(&self, from: usize, to: usize) -> std::collections::HashSet<&str> {
        (from..self.toks.len().min(to.saturating_add(1)))
            .filter(|&k| {
                self.punct(k + 1, b'=')
                    && !self.punct(k + 2, b'=')
                    && !self.punct(k + 2, b'>')
                    && !self.qualified(k)
                    && !self.declared(k)
            })
            .filter_map(|k| self.ident(k))
            .collect()
    }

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
            let raise = if u.terminal_fs {
                0
            } else {
                let module = modules.of.get(u.tok).copied().unwrap_or(FILE);
                *raises
                    .entry(module)
                    .or_insert_with(|| self.reach(modules.range(module), followed, found))
            };
            let rel = join(&u.rel, &"../".repeat(raise as usize));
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

    pub(crate) fn reach(
        &self,
        (from, to): (usize, usize),
        followed: &Followed,
        found: &Found,
    ) -> u32 {
        let lo = followed.functions.partition_point(|f| f.at < from);
        let hi = followed.functions.partition_point(|f| f.at <= to);
        let inside = &followed.functions[lo..hi];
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
        let has_site = |f: &Function| {
            let next = followed.sites.partition_point(|&s| s <= f.open);
            followed.sites.get(next).is_some_and(|&s| s < f.close)
        };
        let mut handed: Vec<bool> = inside.iter().map(has_site).collect();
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
            if self.punct(k + 1, b'=') && !self.punct(k + 2, b'=') && !self.punct(k + 2, b'>') {
                given.push((name, k + 2, statement_end(k + 2)));
            }
            if self.punct(k + 1, b'.') && self.ident(k + 2).is_some() && self.punct(k + 3, b'(') {
                given.push((name, k + 4, close(k + 3)));
            }
        }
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
            if self.punct(k + 1, b'!')
                || (k > 0 && self.punct(k - 1, b'.'))
                || (k > 1 && self.punct(k - 1, b':') && self.punct(k - 2, b':'))
                || self.punct(k + 1, b':')
                || NO_VALUES.contains(&name)
                || name.starts_with(|c: char| c.is_ascii_uppercase())
            {
                return false;
            }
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
                    if has(k + 1, close(k + 1)) {
                        return true;
                    }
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

    fn is_pub(&self, fn_at: usize) -> bool {
        (fn_at.saturating_sub(8)..fn_at)
            .rev()
            .take_while(|&k| {
                !self.punct(k, b';')
                    && !self.punct(k, b'{')
                    && !self.punct(k, b'}')
                    && !self.punct(k, b']')
            })
            .any(|k| self.ident(k) == Some("pub"))
    }

    fn private(&self, f: &Function, modules: &Modules, occurrences: Option<&Vec<usize>>) -> bool {
        let visible = self.is_pub(f.at);
        let module = modules.of.get(f.at).copied().unwrap_or(FILE);
        if visible || modules.has_children_elsewhere(module) {
            return false;
        }
        let (from, to) = modules.range(module);
        occurrences.into_iter().flatten().all(|&k| {
            self.declared(k)
                || (k > 0 && self.punct(k - 1, b'.'))
                || (!self.qualified(k)
                    && (k < from || k > to || (self.punct(k + 1, b'(') && self.punct(k + 2, b')'))))
        })
    }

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
        let limit = (at + 64).min(self.toks.len());
        let mut depth = 0usize;
        while at < limit {
            match self.toks[at].kind {
                TokKind::Punct(b'(' | b'[' | b'<') => depth += 1,
                TokKind::Punct(b')' | b']' | b'>') => depth = depth.saturating_sub(1),
                TokKind::Punct(b'=') if depth == 0 => {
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

    fn path(&self, i: usize, cx: &Bindings<'_>, used: &mut Vec<usize>) -> PathMatch {
        let mut frames: Vec<PathFrame> = Vec::new();
        let mut at = i;
        let (mut rels, mut exact, mut end, from_ext) = loop {
            while self.punct(at, b'&') {
                at += 1;
            }
            if self.punct(at, b'(') {
                if frames.len() >= MAX_PATH_DEPTH {
                    return PathMatch::Overflow;
                }
                frames.push(PathFrame::Group(at));
                at += 1;
                continue;
            }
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
            if self.punct(last + 1, b'!') {
                let open = last + 2;
                match name {
                    "env" if self.text(open + 1).as_deref() == Some(MANIFEST_DIR) => {
                        break (vec![String::new()], true, self.matching(open) + 1, false);
                    }
                    "file" if self.punct(open + 1, b')') => {
                        break (vec![String::new()], false, open + 2, false);
                    }
                    "format" => {
                        let Some((prefix, exact)) = self.manifest_format(open) else {
                            return PathMatch::None;
                        };
                        used.push(open + 1);
                        break (vec![prefix], exact, self.matching(open) + 1, false);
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
                        break (vec![String::new()], true, self.matching(open) + 1, false);
                    }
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
                    "Ok" | "Some" if last == at => {
                        if frames.len() >= MAX_PATH_DEPTH {
                            return PathMatch::Overflow;
                        }
                        frames.push(PathFrame::Group(open));
                        at = open + 1;
                        continue;
                    }
                    _ if self.punct(open + 1, b')') && !self.declared(at) => {
                        if last == at
                            && let Some((rel, ext)) = cx.returns.get(name)
                        {
                            break (vec![rel.clone()], true, open + 2, *ext);
                        }
                        if let Some(ext) = self.match_external_call(at, last, name, cx.external) {
                            break (vec![ext.rel.to_owned()], true, open + 2, true);
                        }
                        return PathMatch::None;
                    }
                    _ => return PathMatch::None,
                }
            }
            if last == at && !self.punct(at + 1, b':') && !self.declared(at) {
                let Some((rels, ext)) = cx.get(name) else {
                    return PathMatch::None;
                };
                break (rels, true, at + 1, ext);
            }
            return PathMatch::None;
        };

        loop {
            if !self.methods(&mut rels, &mut exact, &mut end, cx, used) {
                return PathMatch::Overflow;
            }
            match frames.pop() {
                None => return PathMatch::Paths(rels, exact, end, from_ext),
                Some(PathFrame::Group(open)) => {
                    (rels, exact, end) = self.closed(rels, exact, end, self.matching(open));
                }
                Some(PathFrame::Concat(open)) => {
                    match self.concat_tail(rels, exact, end, open, used) {
                        PathMatch::Paths(next_rels, next_exact, next_end, _) => {
                            (rels, exact, end) = (next_rels, next_exact, next_end);
                        }
                        PathMatch::Overflow => return PathMatch::Overflow,
                        PathMatch::None => return PathMatch::None,
                    }
                }
            }
        }
    }

    fn match_external_call<'e>(
        &self,
        at: usize,
        last: usize,
        name: &str,
        external: &'e [ExternalBinding<'e>],
    ) -> Option<&'e ExternalBinding<'e>> {
        if external.is_empty() {
            return None;
        }
        if last == at {
            return external.iter().find(|e| e.bare == Some(name));
        }
        let first = self.ident(at)?;
        let prev = self.ident(last - 3)?;
        external.iter().find(|e| {
            e.fn_name == name
                && e.qualified_roots
                    .iter()
                    .any(|&root| root == first || root == prev)
        })
    }

    fn methods(
        &self,
        rels: &mut Vec<String>,
        exact: &mut bool,
        at: &mut usize,
        cx: &Bindings<'_>,
        used: &mut Vec<usize>,
    ) -> bool {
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
                    if !try_join_all(rels, &segment) {
                        return false;
                    }
                    used.push(argument);
                }
                ("parent", None) if close == argument => {
                    if !try_join_all(rels, "..") {
                        return false;
                    }
                    used.push(*at + 1);
                }
                ("and_then" | "map", None)
                    if close == argument + 4
                        && self.punct(argument + 1, b':')
                        && self.punct(argument + 2, b':')
                        && self.ident(argument + 3) == Some("parent") =>
                {
                    if !try_join_all(rels, "..") {
                        return false;
                    }
                    used.push(argument + 3);
                }
                (name, _) if SAME_PATH.contains(&name) || ERROR_CONTEXT_METHODS.contains(&name) => {
                }
                (name, None) if JOIN_FNS.contains(&name) => {
                    let arg_ident = (close == argument + 1)
                        .then(|| self.ident(argument))
                        .flatten();
                    if let Some(var) = arg_ident
                        && let Some(const_seg) = cx.const_strings.get(var)
                        && !const_seg.starts_with('/')
                    {
                        if !try_join_all(rels, const_seg) {
                            return false;
                        }
                        *at = close + 1;
                        continue;
                    }
                    if let Some(var) = arg_ident
                        && let Some(variants) = cx.get_loop_strings(var)
                        && !variants.is_empty()
                        && rels.len().saturating_mul(variants.len()) <= MAX_EXPANDED_PATHS
                        && variants.iter().all(|v| !v.starts_with('/'))
                    {
                        let mut expanded = Vec::with_capacity(rels.len() * variants.len());
                        let mut total = 0usize;
                        for rel in rels.iter() {
                            for v in variants {
                                let bound = rel.len().saturating_add(v.len()).saturating_add(1);
                                if bound > MAX_EXPANDED_PATH_BYTES {
                                    return false;
                                }
                                total = total.saturating_add(bound);
                                if total > MAX_EXPANDED_TOTAL_BYTES {
                                    return false;
                                }
                                expanded.push(join(rel, v));
                            }
                        }
                        *rels = expanded;
                        *at = close + 1;
                        continue;
                    }
                    if let Some(prefix) = self.format_prefix(argument)
                        && !try_join_all(rels, &prefix)
                    {
                        return false;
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
        true
    }

    fn concat_tail(
        &self,
        mut rels: Vec<String>,
        exact: bool,
        mut at: usize,
        open: usize,
        used: &mut Vec<usize>,
    ) -> PathMatch {
        let close = self.matching(open);
        let mut rest = String::new();
        let mut literals = Vec::new();
        while exact && self.punct(at, b',') && self.is_str(at + 1) {
            let Some(piece) = self.text(at + 1) else {
                return PathMatch::None;
            };
            if rest.len().saturating_add(piece.len()) > MAX_EXPANDED_PATH_BYTES {
                return PathMatch::Overflow;
            }
            rest.push_str(&piece);
            literals.push(at + 1);
            at += 2;
        }
        if self.punct(at, b',') {
            at += 1;
        }
        if at != close || !rest.starts_with('/') {
            if !rest.is_empty() && !rest.starts_with('/') && !try_join_all(&mut rels, "..") {
                return PathMatch::Overflow;
            }
            return PathMatch::Paths(rels, false, if at == close { close + 1 } else { at }, false);
        }
        used.extend(literals);
        let trimmed = rest.trim_start_matches('/');
        if !try_join_all(&mut rels, trimmed) {
            return PathMatch::Overflow;
        }
        PathMatch::Paths(rels, true, close + 1, false)
    }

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

    fn closed(
        &self,
        rels: Vec<String>,
        exact: bool,
        end: usize,
        close: usize,
    ) -> (Vec<String>, bool, usize) {
        if end == close {
            (rels, exact, close + 1)
        } else {
            (rels, false, end)
        }
    }

    fn declared(&self, i: usize) -> bool {
        i > 0
            && matches!(
                self.ident(i - 1),
                Some("let" | "mut" | "const" | "static" | "fn")
            )
    }
}

const MANIFEST_DIR: &str = "CARGO_MANIFEST_DIR";

const ANCHORS: &[&[u8]] = &[b"CARGO_MANIFEST_DIR", b"file!"];

pub(crate) fn join(rel: &str, segment: &str) -> String {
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

fn charge_followed(total: &mut usize, strings: &[String]) -> bool {
    charge_bytes(total, strings.iter().map(String::len))
}

fn charge_bytes(total: &mut usize, lens: impl Iterator<Item = usize>) -> bool {
    for len in lens {
        *total = total
            .saturating_add(len)
            .saturating_add(std::mem::size_of::<Use>());
    }
    *total <= MAX_FOLLOWED_BYTES
}

fn try_join_all(rels: &mut [String], segment: &str) -> bool {
    let mut total = 0usize;
    for rel in rels.iter() {
        let bound = rel.len().saturating_add(segment.len()).saturating_add(1);
        if bound > MAX_EXPANDED_PATH_BYTES {
            return false;
        }
        total = total.saturating_add(bound);
        if total > MAX_EXPANDED_TOTAL_BYTES {
            return false;
        }
    }
    for rel in rels.iter_mut() {
        *rel = join(rel, segment);
    }
    true
}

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
    fn constant_read_dir_arguments_name_their_directory() {
        for source in [
            r#"const DIR: &str = "../lib-a/tests";
               fn check() { for file in std::fs::read_dir(DIR).unwrap() { read(file); } }"#,
            r#"const DIR: &str = concat!("../lib-a/", "tests");
               fn check() { for file in std::fs::read_dir(DIR).unwrap() { read(file); } }"#,
        ] {
            assert_eq!(anchored(source), ["../lib-a/tests"], "{source}");
        }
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
        assert_eq!(
            shapes(r#"fn f() { root.join("src").join(name).join("out"); }"#),
            ["src", "out"]
        );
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
        assert_eq!(tests.cwd, Some(1));
        let src = br#"fn fixture() { read("fixtures/one.json"); }"#;
        let (always, tests) = names_by_build(src, true);
        assert!(always.is_empty());
        assert_eq!(shapes(&tests), ["fixtures/one.json"]);
        let src = b"#![cfg(test)]\nfn fixture() { read(\"fixtures/one.json\"); }";
        let (always, tests) = names_by_build(src, false);
        assert!(always.is_empty());
        assert_eq!(shapes(&tests), ["fixtures/one.json"]);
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
        assert_eq!(
            names(
                b"fn f(dir: &Path) { Command::new(\"git\").current_dir(dir); }",
                false
            )
            .cwd,
            None
        );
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
        let n = names(src.as_bytes(), false);
        assert_eq!(
            n.anchored.iter().map(|a| &*a.rel).collect::<Vec<_>>(),
            ["../../pnpm-lock.yaml"]
        );
        assert_eq!(n.ups, 0);
        assert_eq!(
            anchored(
                r#"fn f() { let dir = env!("CARGO_MANIFEST_DIR"); read(format!("{dir}/data")); }"#
            ),
            [""]
        );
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
        assert_eq!(
            n.anchored.iter().map(|a| &*a.rel).collect::<Vec<_>>(),
            ["../../tests/fixtures/lockfiles", "../../tests/cases"]
        );
        assert_eq!(n.ups, 0);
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
        assert!(
            anchored(r#"fn root() -> PathBuf { PathBuf::from(env!("CARGO_MANIFEST_DIR")) }"#)
                .is_empty()
        );
    }

    #[test]
    fn a_path_is_raised_by_the_parent_steps_of_the_functions_it_is_handed_to() {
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
        let depth = 10_000;
        let parens = format!(
            "// CARGO_MANIFEST_DIR\nfn f() {{ let _ = {}1{}; }}\n",
            "(".repeat(depth),
            ")".repeat(depth)
        );
        let n = names(parens.as_bytes(), false);
        assert!(n.overflow);

        let constructors = format!(
            "fn f() {{ let _ = {}env!(\"CARGO_MANIFEST_DIR\"){}; }}\n",
            "Path::new(".repeat(2_000),
            ")".repeat(2_000)
        );
        let n = names(constructors.as_bytes(), false);
        assert!(n.overflow);

        let concats = format!(
            "fn f() {{ let _ = {}env!(\"CARGO_MANIFEST_DIR\"){}; }}\n",
            "concat!(".repeat(2_000),
            ", \"/a\")".repeat(2_000)
        );
        let n = names(concats.as_bytes(), false);
        assert!(n.overflow);

        let in_test = format!(
            "fn prod() {{ let _ = \"schemas/job.json\"; }}\n#[cfg(test)]\nmod tests {{\nfn t() {{ \
             let _ = {}env!(\"CARGO_MANIFEST_DIR\"){}; }}\n}}\n",
            "(".repeat(100),
            ")".repeat(100)
        );
        let (always, tests) = names_by_build(in_test.as_bytes(), false);
        assert!(!always.overflow);
        assert!(tests.overflow);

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

    #[test]
    fn repeated_constant_joins_emit_overflow_without_unbounded_expansion() {
        let seg = "a".repeat(512);
        let joins = ".join(BIG)".repeat(32);
        let src = format!(
            "const BIG: &str = \"{seg}\";\nfn f() {{ let p = \
             std::path::Path::new(env!(\"CARGO_MANIFEST_DIR\")){joins}; std::fs::read(p); }}\n"
        );
        let n = names(src.as_bytes(), false);
        assert!(n.overflow);
    }

    #[test]
    fn repeated_copies_of_expanded_paths_exhaust_the_file_budget() {
        let seg = "a".repeat(4000);
        let src = format!(
            "const BIG: &str = \"{seg}\";\nfn root() -> PathBuf {{ \
             std::path::Path::new(env!(\"CARGO_MANIFEST_DIR\")).join(BIG) }}\nfn f() {{ {} }}\n",
            "g(root());".repeat(4096)
        );
        let (always, tests) = names_by_build(src.as_bytes(), false);
        assert!(always.overflow);
        assert!(tests.overflow);

        let list = format!("\"{seg}\",").repeat(8);
        let src = format!(
            "const L: &[&str] = &[{list}];\nconst _: &str = env!(\"CARGO_MANIFEST_DIR\");\nfn f() \
             {{ {} }}\n",
            "for x in L {}".repeat(512)
        );
        assert!(names(src.as_bytes(), false).overflow);
    }

    #[test]
    fn overly_wide_tuple_loops_exhaust_the_file_budget() {
        let src = |width: usize| {
            let vars: String = (0..width).map(|i| format!("v{i},")).collect();
            format!(
                "fn f() {{ let r = std::path::Path::new(env!(\"CARGO_MANIFEST_DIR\")); for \
                 ({vars}) in [({})] {{ g(r.join(v0)); }} }}\n",
                "\"a\",".repeat(width)
            )
        };
        assert!(!names(src(8).as_bytes(), false).overflow);
        assert!(names(src(2000).as_bytes(), false).overflow);
    }
}
