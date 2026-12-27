//! Path names: the strings of a file that look like a file name or path, as a
//! per-file fact any language plugin can emit.
//!
//! A read whose path cannot be evaluated (a parameter, the result of a call, a
//! value built by code the analysis does not follow) still reads a path that
//! was assembled from text. Like a conservative garbage collector, which treats
//! every word that could be a pointer as one, a change query treats every
//! string that could be (part of) a path as a possible name of the repository
//! files of that shape (`turborepo_trace_graph::names`). This module is
//! the language-neutral half of collecting them: what a name is ([`shape_of`],
//! defined once for every language), what a file's names are ([`Names`]), and
//! how they travel with the file's extraction as a fact ([`Fact`],
//! [`RefSink::fact`](crate::RefSink::fact), [`decode_as`]).
//!
//! # What a plugin does
//!
//! Walk the string literals of the file (not import specifiers: those are
//! references already) and give each to a [`Collector`]: [`Collector::string`]
//! with the decoded text, whether the literal is an argument of a path function
//! of the language (`path.join`, `filepath.Join`, `os.Open`), and its line. Set
//! [`Names::anchor`], [`Names::cwd`] and [`Names::test_path`] for the
//! language's ways to name the file's own location, the working directory and
//! the running test, and emit `sink.fact(&names)` when
//! [`Names::is_empty`] is false. The names of code that only the tests of the
//! file's own package load go into a second fact ([`TEST_TAG`]). A language
//! whose records should then be bounded by names is listed by the caller of
//! `turborepo_trace_graph::AffectedOptions::named`.
//!
//! # What is a name
//!
//! A string is first split into words at whitespace and at characters that
//! separate values rather than belong to a file name (`=`, `,`, `;`, `|`, `&`,
//! quotes), so a path inside a command line or a message is found
//! (`'--config=configs/a.json'`); a word is cut at `?` or `#`. Words with a `:`
//! (URLs, `node:fs`, route parameters) are not names. Each word is reduced to a
//! *shape*, a run of literal path segments:
//!
//! - a leading `./`, `../` or `/` and a trailing `/` are dropped (the base is
//!   unknown);
//! - a hole (a template substitution, written as [`HOLE`]; a glob wildcard; a
//!   brace group) drops the leading segments that have one and ends the shape
//!   before the next segment with one; what follows is kept as the *rest*
//!   ([`Name::rest`]), a pattern the path below the shape has to fit:
//!   `fixtures/${name}.json` names the `.json` files below a directory
//!   `fixtures`, `/docs/configuration${x}` names what starts with
//!   `configuration` in a directory `docs`, `/services/${id}/apply` needs an
//!   `apply` below `services`. A hole stands for any text, with separators or
//!   empty;
//! - a `.` or `..` segment inside restarts the shape after it;
//! - `@scope/name/rest` names `rest` (the package directory is not known here).
//!
//! The shape is a name when one of these holds ([`NameKind`]):
//!
//! | kind | condition | example |
//! |---|---|---|
//! | `Path` | at least two segments, or one segment written with path syntax (a separator, a hole next to a separator) | `fixtures/a.json`, `./data`, `/snapshots/${id}` |
//! | `File` | one segment with an extension | `schema.sql` |
//! | `Word` | one plain segment that is an argument of a path function | `join(dir, 'fixtures', name)` |
//!
//! A bare word anywhere else is not a name: `'user'`, `'api'` and `'test'` are
//! directory names in most repositories, and treating them as names selects
//! everything.
//!
//! # The fact
//!
//! `names:<anchor>,<cwd>,<test_path>,<ups>,<overflow>[,<moves>]` (`<moves>`
//! when not `0`: `1` when [`Names::moves_base`] is set, `3` when
//! [`Names::chdir`] is set too) followed by one
//! `\n<line>\t<shape>` per name, or `\n<line>\t<shape>\t<rest>` for a name with
//! a rest; lines are 1-based, `0` is "none". Shapes and rests contain no
//! control characters. When the plugin knows where the strings are, `<line>` is
//! `<line>@<first>` or `<line>@<first>-<last>`: the byte offsets of the first
//! and the last string with that name ([`line_and_span`]), so that a
//! consumer can leave out the names inside a region of the file (a table whose
//! values an analysis resolved). A `^` at the end of the field marks a name
//! whose string climbs ([`Name::climbs`], [`climbs`]); `>k` instead marks a
//! name whose strings climb at most `k` directories from the working
//! directory ([`Name::climbs_from_cwd`], [`climbs_from_cwd`]).
//!
//! A rest is a list of elements joined with `/`: a literal segment; `text*`, a
//! segment that starts with the text, followed by any number of segments;
//! `*text`, any number of segments and one that ends with the text; `*`, any
//! number of segments.
//!
//! # Anchored names
//!
//! A base that is not a string (the file's own location, the working directory)
//! names everything below it: [`Names::anchor`], [`Names::cwd`]. A plugin that
//! follows where such a base goes replaces that with [`Anchored`] entries, one
//! per place the base (or a path built on it) leaves what the plugin evaluates:
//! the directory it had there, relative to the base, and what is read in it
//! (everything at or below, or the files directly in it that match a pattern,
//! for a directory handed to a function known to read only those).
//! [`Names::anchor`] and [`Names::cwd`] are then `None`: the entries say all
//! there is. In the fact an entry is a line
//! `\n@<L|C><?><!>\t<line>\t<rel>\t<pattern>`: `L` for the file's directory,
//! `C` for the working directory; `?` marks an entry that only counts
//! while the file has a counted record at that line
//! ([`Anchored::conditional`]); `!` marks an entry whose directory the parent
//! steps of the file are applied to already ([`Anchored::raised`]); `<rel>` is
//! a normalized relative path (`` for the base itself, `../..`, `../fixtures`);
//! `<pattern>` is `**` or a file-name glob with `*`.

use std::collections::{HashMap, hash_map::Entry};

use crate::Fact;

/// The tag of a names fact (its [`Fact::TAG`]).
pub const TAG: &str = "names:";
/// The tag of the names fact of the code of a file that only the tests of its
/// own package load (a Rust `#[cfg(test)]` item, a `#[test]` function, a file
/// below `tests/`): a package that depends on the file's package is built
/// without it. Same format ([`TestNames`], [`decode_as`]). A consumer counts
/// these names for the entries of the file's package only.
pub const TEST_TAG: &str = "names-test:";
/// Maximum length of a word considered.
pub const MAX_LEN: usize = 300;
/// Maximum length of a string or template piece considered.
pub const MAX_STRING: usize = 8192;
/// Maximum value of [`Names::ups`].
pub const MAX_UPS: u32 = 64;
/// Maximum names per file. A file with more names everything
/// ([`Names::overflow`]).
pub const MAX_NAMES: usize = 16_384;
/// The hole marker inside a string given to [`shape_of`]: a part that is not
/// literal text.
pub const HOLE: char = '\u{1}';

/// Why a shape is a name.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum NameKind {
    /// Two or more segments, or one segment written with path syntax.
    Path,
    /// One segment with an extension.
    File,
    /// One plain segment in an argument of a path function.
    Word,
}

/// One name of a file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Name {
    /// Literal segments joined with `/`; never empty, no leading or trailing
    /// `/`.
    pub shape: Box<str>,
    /// What the path below the shape has to fit (see the module documentation);
    /// `None`: anything.
    pub rest: Option<Box<str>>,
    /// Why it is a name.
    pub kind: NameKind,
    /// 1-based line of the string (its first occurrence).
    pub line: u32,
    /// Byte offsets of the first and the last string with this name, when
    /// known.
    pub span: Option<(u32, u32)>,
    /// A string with this name was written with parent steps that lead out of
    /// the directory it starts from (`../fixtures/a.json`, `join(base,
    /// '..', 'data')`): the code says that the path leaves. A consumer that
    /// assumes a path stays inside some directory (the package assumption
    /// of `turborepo_trace_graph::names`) does not hold such a name to
    /// it. Not set for a literal path from the file's own location: where that
    /// goes is an [`Anchored`] entry.
    pub climbs: bool,
    /// Every string with this name that climbs (when [`Name::climbs`] is not
    /// set) climbs from the working directory of the process, or from a
    /// directory below it, by at most this many directories (`0`: none climbs).
    /// A plugin sets it for a language whose relative paths are relative to
    /// the working directory and whose strings it does not see joined onto
    /// another base that leads above it (the Go plugin:
    /// `turborepo_trace_lang_go::names`). A consumer that keeps a name inside a
    /// package can then name `R` at the `1..=k` directories above the working
    /// directory, instead of `R` anywhere (`turborepo_trace_graph::names`,
    /// "Strings that climb from the working directory").
    pub climbs_from_cwd: u32,
}

/// One place where a base that is not a string leaves what the plugin evaluates
/// (see the module documentation).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Anchored {
    /// The base is the working directory; otherwise the directory of the file.
    pub cwd: bool,
    /// 1-based line.
    pub line: u32,
    /// The directory, relative to the base: normalized, `""` for the base
    /// itself, leading `..` segments for directories above it.
    pub rel: Box<str>,
    /// What is read there: `**` for everything at or below the directory,
    /// otherwise a file-name pattern (literal text and `*`) for files
    /// directly in it.
    pub pattern: Box<str>,
    /// The entry counts only while the file has a counted uncertainty record at
    /// [`Anchored::line`]: the path continues with text another layer owns (the
    /// environment), and that layer's verdict on the record at the same place
    /// decides.
    pub conditional: bool,
    /// The plugin applied the parent steps that can reach the path itself, the
    /// ones of the code around the use: a consumer does not raise the
    /// directory by the parent steps of the whole file ([`Names::ups`]). Only
    /// for an entry at the file's location.
    pub raised: bool,
}

/// The pattern of an [`Anchored`] entry that names everything at or below its
/// directory.
pub const EVERYTHING_BELOW: &str = "**";

/// The names of one file.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Names {
    /// Distinct shapes, in source order.
    pub names: Vec<Name>,
    /// Line of the first use of the file's own location (`__dirname`,
    /// `import.meta.url`) that is not a literal path below it.
    pub anchor: Option<u32>,
    /// Line of the first use of the working directory (`cwd()`, `INIT_CWD`,
    /// `PWD`).
    pub cwd: Option<u32>,
    /// Line of the first use of the runner's current test file (`testPath`).
    pub test_path: Option<u32>,
    /// Number of `..` segments in strings plus `dirname` calls (at most
    /// [`MAX_UPS`]), outside literal paths below the file's location: how
    /// far above its own directory or the working directory the file can
    /// reach.
    pub ups: u32,
    /// More than [`MAX_NAMES`] names: the file is taken to name every path.
    pub overflow: bool,
    /// The file can move a relative path away from the working directory the
    /// process started in, for the files of its directory (a Go package): it
    /// changes the working directory (`os.Chdir`), or it holds a string that
    /// only climbs (`"../.."`), which can be the base of another string. A
    /// consumer then does not take the climbing strings of that directory's
    /// files from the working directory ([`Name::climbs_from_cwd`]).
    pub moves_base: bool,
    /// The file changes the working directory of the process (`os.Chdir`): the
    /// relative paths of the files of its directory, literal ones too, can be
    /// taken from anywhere. A consumer then lets the names of those files name
    /// their paths anywhere, not only inside a package. Implies
    /// [`Names::moves_base`].
    pub chdir: bool,
    /// Where the file's location and the working directory go, when the plugin
    /// followed every use of them ([`Anchored`]).
    pub anchored: Vec<Anchored>,
}

impl Names {
    /// Whether the file has no name and no anchor.
    pub fn is_empty(&self) -> bool {
        self.names.is_empty()
            && self.anchored.is_empty()
            && self.anchor.is_none()
            && self.cwd.is_none()
            && self.test_path.is_none()
            && !self.overflow
            && !self.moves_base
            && !self.chdir
    }

    /// The fact with the tag `tag` ([`TAG`], [`TEST_TAG`]).
    pub fn encode_as(&self, tag: &str) -> String {
        let mut out = String::with_capacity(tag.len() + 16 + self.names.len() * 24);
        out.push_str(tag);
        out.push_str(&format!(
            "{},{},{},{},{}",
            self.anchor.unwrap_or(0),
            self.cwd.unwrap_or(0),
            self.test_path.unwrap_or(0),
            self.ups,
            u8::from(self.overflow)
        ));
        // Bit 0: the base can move; bit 1: the working directory changes.
        let moves = u8::from(self.moves_base || self.chdir) | (u8::from(self.chdir) << 1);
        if moves != 0 {
            out.push_str(&format!(",{moves}"));
        }
        for n in &self.names {
            out.push('\n');
            out.push_str(&n.line.to_string());
            if let Some((first, last)) = n.span {
                out.push('@');
                out.push_str(&first.to_string());
                if last != first {
                    out.push('-');
                    out.push_str(&last.to_string());
                }
            }
            if n.climbs {
                out.push('^');
            } else if n.climbs_from_cwd > 0 {
                out.push('>');
                out.push_str(&n.climbs_from_cwd.to_string());
            }
            out.push('\t');
            out.push_str(&n.shape);
            if let Some(rest) = &n.rest {
                out.push('\t');
                out.push_str(rest);
            }
        }
        for a in &self.anchored {
            out.push_str(&format!(
                "\n@{}{}{}\t{}\t{}\t{}",
                if a.cwd { 'C' } else { 'L' },
                if a.conditional { "?" } else { "" },
                if a.raised { "!" } else { "" },
                a.line,
                a.rel,
                a.pattern
            ));
        }
        out
    }
}

/// A names fact, read in place.
#[derive(Copy, Clone, Debug)]
pub struct Encoded<'a> {
    /// See [`Names::anchor`].
    pub anchor: Option<u32>,
    /// See [`Names::cwd`].
    pub cwd: Option<u32>,
    /// See [`Names::test_path`].
    pub test_path: Option<u32>,
    /// See [`Names::ups`].
    pub ups: u32,
    /// See [`Names::overflow`].
    pub overflow: bool,
    /// See [`Names::moves_base`].
    pub moves_base: bool,
    /// See [`Names::chdir`].
    pub chdir: bool,
    body: &'a str,
}

impl<'a> Encoded<'a> {
    /// The names: `(line, shape, rest)`.
    pub fn names(&self) -> impl Iterator<Item = (u32, &'a str, Option<&'a str>)> + 'a {
        self.shapes()
            .map(|(line, shape, rest)| (line_and_span(line).0, shape, rest))
    }

    /// The names without parsing the lines: `(line as text, shape, rest)`.
    pub fn shapes(&self) -> impl Iterator<Item = (&'a str, &'a str, Option<&'a str>)> + 'a {
        self.body.split('\n').filter_map(|l| {
            if l.starts_with('@') {
                return None;
            }
            let (line, shape) = l.split_once('\t')?;
            Some(match shape.split_once('\t') {
                Some((shape, rest)) => (line, shape, Some(rest)),
                None => (line, shape, None),
            })
        })
    }

    /// The anchored entries ([`Names::anchored`]).
    pub fn anchored(&self) -> impl Iterator<Item = Anchored> + 'a {
        self.body.split('\n').filter_map(|l| {
            let mut it = l.strip_prefix('@')?.split('\t');
            let head = it.next()?;
            let line = it.next()?.parse().ok()?;
            let rel = it.next()?;
            let pattern = it.next()?;
            Some(Anchored {
                cwd: head.starts_with('C'),
                line,
                rel: rel.into(),
                pattern: pattern.into(),
                conditional: head.contains('?'),
                raised: head.contains('!'),
            })
        })
    }

    /// Whether there is nothing in it.
    pub fn is_empty(&self) -> bool {
        self.body.is_empty()
            && self.anchor.is_none()
            && self.cwd.is_none()
            && self.test_path.is_none()
            && !self.overflow
            && !self.moves_base
            && !self.chdir
    }
}

/// Whether the first field of a name marks it as climbing ([`Name::climbs`]).
pub fn climbs(field: &str) -> bool {
    field.ends_with('^')
}

/// How many directories the strings of a name climb from the working directory,
/// by the first field of the name ([`Name::climbs_from_cwd`]); `0`: not
/// marked.
pub fn climbs_from_cwd(field: &str) -> u32 {
    field
        .rsplit_once('>')
        .and_then(|(_, k)| k.parse().ok())
        .unwrap_or(0)
}

/// How a word climbs out of the directory it starts from: the number of
/// directories it climbs above it (`0`: it does not, [`climbs_out`]) and the
/// segments that are left below the highest of them, after each `..` took
/// back the segment before it (`a/b/../../../x/y` climbs 1 and leaves
/// `x/y`). `.` and empty segments are skipped; a hole is a segment.
pub fn climb_of(word: &str) -> (u32, Vec<&str>) {
    let mut up = 0u32;
    let mut down: Vec<&str> = Vec::new();
    for s in word.split('/') {
        match s {
            "" | "." => {}
            ".." => {
                if down.pop().is_none() {
                    up += 1;
                }
            }
            s => down.push(s),
        }
    }
    (up, down)
}

/// Whether the path `word` leads out of the directory it starts from: a `..`
/// segment with no named segment before it left to remove (`../a`, `a/../../b`;
/// not `a/../b`). A hole counts as a segment.
pub fn climbs_out(word: &str) -> bool {
    let mut depth = 0u32;
    for s in word.split('/') {
        match s {
            "" | "." => {}
            ".." if depth == 0 => return true,
            ".." => depth -= 1,
            _ => depth += 1,
        }
    }
    false
}

/// The line and the offsets of the first and last occurrence in the first field
/// of a name (`<line>`, `<line>@<first>`, `<line>@<first>-<last>`, each with an
/// optional `^` or `>k`).
pub fn line_and_span(field: &str) -> (u32, Option<(u32, u32)>) {
    let field = field.strip_suffix('^').unwrap_or(field);
    let field = field.split_once('>').map_or(field, |(f, _)| f);
    let Some((line, span)) = field.split_once('@') else {
        return (field.parse().unwrap_or(0), None);
    };
    let (first, last) = span.split_once('-').unwrap_or((span, span));
    let span = match (first.parse(), last.parse()) {
        (Ok(a), Ok(b)) => Some((a, b)),
        _ => None,
    };
    (line.parse().unwrap_or(0), span)
}

impl Fact for Names {
    const TAG: &'static str = TAG;

    type Decoded<'a> = Encoded<'a>;

    fn encode(&self) -> String {
        self.encode_as(TAG)
    }

    fn decode(fact: &str) -> Option<Encoded<'_>> {
        decode_as(fact, TAG)
    }
}

/// The names of the code of a file that only the tests of its own package load
/// (a Rust `#[cfg(test)]` item, a `#[test]` function, a file below `tests/`):
/// a [`Names`] fact stored under [`TEST_TAG`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TestNames(pub Names);

impl Fact for TestNames {
    const TAG: &'static str = TEST_TAG;

    type Decoded<'a> = Encoded<'a>;

    fn encode(&self) -> String {
        self.0.encode_as(TEST_TAG)
    }

    fn decode(fact: &str) -> Option<Encoded<'_>> {
        decode_as(fact, TEST_TAG)
    }
}

/// Reads a names fact with the tag `tag` ([`TAG`], [`TEST_TAG`]).
pub fn decode_as<'a>(fact: &'a str, tag: &str) -> Option<Encoded<'a>> {
    let rest = fact.strip_prefix(tag)?;
    let (head, body) = rest.split_once('\n').unwrap_or((rest, ""));
    let mut it = head.split(',').map(|x| x.parse::<u32>().unwrap_or(0));
    let line = |x: u32| (x > 0).then_some(x);
    let (anchor, cwd, test_path) = (line(it.next()?), line(it.next()?), line(it.next()?));
    let (ups, overflow) = (it.next()?, it.next()? != 0);
    let moves = it.next().unwrap_or(0);
    Some(Encoded {
        anchor,
        cwd,
        test_path,
        ups,
        overflow,
        moves_base: moves != 0,
        chdir: moves & 2 != 0,
        body,
    })
}

/// Characters that separate words inside a string.
pub fn separates(c: char) -> bool {
    (c <= ' ' && c != HOLE)
        || c == '\u{7f}'
        || matches!(
            c,
            '=' | ',' | ';' | '|' | '&' | '"' | '\'' | '`' | '\\' | '<' | '>' | '^' | '!' | '%'
        )
}

/// The words of a string that can be names: split at [`separates`], cut at `?`
/// and `#`, without the words that have a `:`.
pub fn words(value: &str) -> impl Iterator<Item = &str> {
    value.split(separates).filter_map(|w| {
        let w = w.split(['?', '#']).next().unwrap_or("");
        (!w.is_empty() && w.len() <= MAX_LEN && !w.contains(':') && !w.starts_with("//"))
            .then_some(w)
    })
}

/// Number of `..` segments of a word.
pub fn ups_of(word: &str) -> u32 {
    word.split('/').filter(|s| *s == "..").count() as u32
}

/// Whether a word has a segment that is not `.` or `..`.
pub fn goes_down(word: &str) -> bool {
    word.split('/').any(|s| !matches!(s, "" | "." | ".."))
}

fn literal_segment(s: &str) -> bool {
    !s.is_empty()
        && s.bytes().all(|c| {
            c.is_ascii_alphanumeric()
                || matches!(
                    c,
                    b'_' | b'.' | b'@' | b'+' | b'~' | b'$' | b'(' | b')' | b'[' | b']' | b'-'
                )
        })
        && s.bytes().any(|c| c.is_ascii_alphanumeric())
}

/// Whether `s` is `stem.ext`: a name with an extension of letters and digits
/// that is not a number (`1.5`, `v1.2`).
fn has_extension(s: &str) -> bool {
    let Some((stem, ext)) = s.rsplit_once('.') else {
        return false;
    };
    !stem.is_empty()
        && !ext.is_empty()
        && ext.len() <= 10
        && ext.bytes().all(|c| c.is_ascii_alphanumeric())
        && ext.bytes().any(|c| c.is_ascii_alphabetic())
        && stem.bytes().any(|c| c.is_ascii_alphabetic())
}

/// The shape and kind of the word `value` (holes are [`HOLE`]); `path_arg`: it
/// is an argument of a path function. `None`: not a name.
pub fn shape_of(value: &str, path_arg: bool) -> Option<(String, NameKind)> {
    pattern_of(value, path_arg).map(|(shape, _, kind)| (shape, kind))
}

/// One element of a rest for the segment `seg` of a word, and whether the rest
/// goes on after it. `None`: the segment says nothing that can be checked (the
/// rest ends before it).
fn rest_element(seg: &str) -> Option<(String, bool)> {
    // A hole of any kind is `*`; a brace group and everything after it in the
    // segment too.
    let mut text = String::with_capacity(seg.len());
    for c in seg.chars() {
        match c {
            '{' | '}' => {
                text.push('*');
                break;
            }
            HOLE | '*' => {
                if !text.ends_with('*') {
                    text.push('*');
                }
            }
            c => text.push(c),
        }
    }
    let literal = |t: &str| t.is_empty() || literal_segment(t);
    match text.find('*') {
        None => literal_segment(&text).then_some((text, true)),
        Some(_) if text == "*" => Some((text, true)),
        // `*text`: the hole may hold separators, so any segments may come first.
        Some(0) if !text[1..].contains('*') => literal(&text[1..]).then_some((text, true)),
        // `text*`, or more holes: only the start of the segment is checked.
        Some(i) if i > 0 && literal(&text[..i]) => {
            let whole = i + 1 == text.len();
            Some((format!("{}*", &text[..i]), whole))
        }
        Some(_) => None,
    }
}

/// The shape, rest and kind of the word `value` (holes are [`HOLE`]);
/// `path_arg`: it is an argument of a path function. `None`: not a name.
pub fn pattern_of(value: &str, path_arg: bool) -> Option<(String, Option<String>, NameKind)> {
    if value.is_empty() || value.len() > MAX_LEN || value.contains(':') || value.starts_with("//") {
        return None;
    }
    if value.chars().any(separates) || value.contains(['?', '#']) {
        return None;
    }
    // Path syntax: a separator anywhere.
    let syntax = value.contains('/');
    let mut segs: Vec<&str> = value.split('/').collect();
    // `@scope/name/rest`: the package's directory is not known here.
    if segs.len() >= 2 && segs[0].starts_with('@') && segs[0].len() > 1 {
        segs.drain(..2);
    }
    // The run of literal segments after the last `.`/`..` and after leading holes.
    let is_hole =
        |s: &str| s.contains(HOLE) || s.contains('*') || s.contains('{') || s.contains('}');
    let mut run: Vec<&str> = Vec::new();
    let mut closed = false;
    // The elements after the run, while they can be checked.
    let mut rest: Vec<String> = Vec::new();
    let mut rest_open = true;
    for s in segs {
        match s {
            "" => {}
            "." | ".." => {
                run.clear();
                closed = false;
                rest.clear();
                rest_open = true;
            }
            s if is_hole(s) => {
                // Leading holes are dropped; a later hole ends the run.
                if !run.is_empty() {
                    closed = true;
                    if rest_open {
                        match rest_element(s) {
                            Some((e, more)) => {
                                rest.push(e);
                                rest_open = more;
                            }
                            None => rest_open = false,
                        }
                    }
                }
            }
            s => {
                if closed {
                    if rest_open {
                        match rest_element(s) {
                            Some((e, more)) => {
                                rest.push(e);
                                rest_open = more;
                            }
                            None => rest_open = false,
                        }
                    }
                    continue;
                }
                if !literal_segment(s) {
                    return None;
                }
                run.push(s);
            }
        }
    }
    let kind = match run.len() {
        0 => return None,
        1 if syntax => NameKind::Path,
        1 if has_extension(run[0]) => NameKind::File,
        1 if path_arg => NameKind::Word,
        1 => return None,
        _ => NameKind::Path,
    };
    // A rest that ends with "anything" says no more than one without it.
    while rest.last().is_some_and(|e| e == "*") {
        rest.pop();
    }
    let rest = (!rest.is_empty()).then(|| rest.join("/"));
    Some((run.join("/"), rest, kind))
}

/// Collects the names of one file.
#[derive(Debug, Default)]
pub struct Collector {
    /// The names so far.
    pub names: Names,
    /// Byte offset of the string the next words come from, when the plugin
    /// knows it.
    pub at: Option<u32>,
    seen: HashMap<(String, Option<String>, NameKind), usize>,
}

impl Collector {
    /// An empty collector.
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds the name of `word` (one word of a string, see [`words`]), if it is
    /// one and new, and marks it as climbing when the word leads out of the
    /// directory it starts from ([`climbs_out`]).
    pub fn word(&mut self, word: &str, path_arg: bool, line: u32) {
        if let Some(i) = self.word_at(word, path_arg, line)
            && climbs_out(word)
        {
            self.mark_climbs(i);
        }
    }

    /// As [`Collector::word`], without the climbing mark: the index of the name
    /// in [`Names::names`], for a plugin that decides later whether the
    /// parent steps of the word count ([`Collector::mark_climbs`]). `None`:
    /// not a name, or over the cap.
    pub fn word_at(&mut self, word: &str, path_arg: bool, line: u32) -> Option<usize> {
        let (shape, rest, kind) = pattern_of(word, path_arg)?;
        let next = self.names.names.len();
        match self.seen.entry((shape.clone(), rest.clone(), kind)) {
            Entry::Occupied(e) => {
                // Seen before: this is its last occurrence so far.
                if let (Some(n), Some(at)) = (self.names.names.get_mut(*e.get()), self.at) {
                    n.span = Some((n.span.map_or(at, |s| s.0), at));
                }
                Some(*e.get())
            }
            Entry::Vacant(_) if next >= MAX_NAMES => {
                self.names.overflow = true;
                None
            }
            Entry::Vacant(e) => {
                e.insert(next);
                self.names.names.push(Name {
                    shape: shape.into(),
                    rest: rest.map(Into::into),
                    kind,
                    line,
                    span: self.at.map(|at| (at, at)),
                    climbs: false,
                    climbs_from_cwd: 0,
                });
                Some(next)
            }
        }
    }

    /// Marks the name at index `i` ([`Collector::word_at`]) as climbing
    /// ([`Name::climbs`]).
    pub fn mark_climbs(&mut self, i: usize) {
        if let Some(n) = self.names.names.get_mut(i) {
            n.climbs = true;
            n.climbs_from_cwd = 0;
        }
    }

    /// Marks the name at index `i` ([`Collector::word_at`]) as one whose
    /// string climbs `k` directories from the working directory
    /// ([`Name::climbs_from_cwd`]); the largest `k` of its strings is kept. A
    /// name marked as climbing from anywhere ([`Collector::mark_climbs`]) stays
    /// so.
    pub fn mark_climbs_from_cwd(&mut self, i: usize, k: u32) {
        if let Some(n) = self.names.names.get_mut(i)
            && !n.climbs
        {
            n.climbs_from_cwd = n.climbs_from_cwd.max(k.min(MAX_UPS));
        }
    }

    /// Adds the names of the string `value` at `line` and counts its `..`
    /// segments. `path_arg`: the string is an argument of a path function
    /// (it counts for a string that is one word).
    pub fn string(&mut self, value: &str, path_arg: bool, line: u32) {
        if value.len() > MAX_STRING {
            return;
        }
        let whole = !value.chars().any(separates);
        for w in words(value) {
            self.names.ups = (self.names.ups + ups_of(w)).min(MAX_UPS);
            self.word(w, path_arg && whole, line);
        }
    }

    /// The names collected.
    pub fn finish(self) -> Names {
        self.names
    }
}

/// The names in the text of a data file that is not JSON (YAML, TOML, plain
/// text): every word of every line, with quotes, brackets and trailing `:`
/// removed.
pub fn scan_text(src: &[u8]) -> Names {
    let mut c = Collector::new();
    for (i, line) in src.split(|&b| b == b'\n').enumerate() {
        if line.len() > MAX_STRING {
            continue;
        }
        let Ok(line) = std::str::from_utf8(line) else {
            continue;
        };
        for word in line.split(|c: char| separates(c) || matches!(c, '[' | ']' | '{' | '}')) {
            c.string(word.trim_end_matches(':'), false, i as u32 + 1);
        }
    }
    c.finish()
}

/// The names in a JSON file: its strings (keys and values).
pub fn scan_json(src: &[u8]) -> Names {
    let mut c = Collector::new();
    let mut line = 1u32;
    let mut i = 0;
    while i < src.len() {
        match src[i] {
            b'\n' => {
                line += 1;
                i += 1;
            }
            b'"' => {
                let start_line = line;
                let mut text: Vec<u8> = Vec::new();
                i += 1;
                while i < src.len() && src[i] != b'"' {
                    match src[i] {
                        b'\\' => {
                            i = push_escape(src, i, &mut text);
                            continue;
                        }
                        b'\n' => line += 1,
                        _ => {}
                    }
                    text.push(src[i]);
                    i += 1;
                }
                i += 1;
                if let Ok(s) = std::str::from_utf8(&text) {
                    c.string(s, false, start_line);
                }
            }
            _ => i += 1,
        }
    }
    c.finish()
}

/// Pushes the escape at `src[i]` (a `\`) to `text` as the text a JSON reader
/// sees, and returns the index after it. `\/` and `\\` are themselves, the
/// character a `\u` escape denotes otherwise (a pair of surrogates as one
/// character), so that a path written with escapes is the path the file names.
/// Any other escape, or a surrogate that is not part of a pair, pushes a space,
/// which separates words: none of them is a character of a path. An escape a
/// JSON reader rejects is read only as far as its `\u`, so that its digits stay
/// text and the closing quote of the string still ends it.
fn push_escape(src: &[u8], i: usize, text: &mut Vec<u8>) -> usize {
    match src.get(i + 1) {
        Some(&c @ (b'/' | b'\\')) => {
            text.push(c);
            i + 2
        }
        // Four hex digits hold no quote, so a `\u` escape with them is read
        // whole; without them the digits are read as text.
        Some(b'u') => match hex4(src, i + 2) {
            Some(high) => {
                let (c, after) = escaped_char(src, high, i + 2);
                match c {
                    Some(c) => text.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes()),
                    None => text.push(b' '),
                }
                after
            }
            None => {
                text.push(b' ');
                i + 2
            }
        },
        _ => {
            text.push(b' ');
            i + 2
        }
    }
}

/// The character the escape whose four hex digits are `high` at `at` denotes,
/// and the index after it: a pair of surrogates is one character. `None`: a
/// surrogate that is not part of a pair, which is no character of a path.
fn escaped_char(src: &[u8], high: u16, at: usize) -> (Option<char>, usize) {
    let (open, low_at) = (at + 4, at + 6);
    if (0xd800..0xdc00).contains(&high) {
        if src.get(open..low_at).is_some_and(|open| open == b"\\u")
            && let Some(low) = hex4(src, low_at)
            && (0xdc00..0xe000).contains(&low)
        {
            let code = 0x10000 + ((high as u32 - 0xd800) << 10) + (low as u32 - 0xdc00);
            return (char::from_u32(code), at + 10);
        }
        return (None, at + 4);
    }
    if (0xdc00..0xe000).contains(&high) {
        return (None, at + 4);
    }
    (char::from_u32(high as u32), at + 4)
}

/// The four hex digits at `at`, as a number.
fn hex4(src: &[u8], at: usize) -> Option<u16> {
    let digits = src.get(at..at + 4)?;
    if !digits.iter().all(u8::is_ascii_hexdigit) {
        return None;
    }
    u16::from_str_radix(std::str::from_utf8(digits).ok()?, 16).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn facts_round_trip() {
        let mut c = Collector::new();
        c.string("fixtures/a.json", false, 3);
        c.string("node scripts/build.js --out=dist/app ../x", false, 7);
        let mut n = c.finish();
        n.anchor = Some(2);
        n.test_path = Some(9);
        let fact = n.encode();
        assert_eq!(
            fact,
            "names:2,0,9,1,0\n3\tfixtures/a.json\n7\tscripts/build.js\n7\tdist/app\n7^\tx"
        );
        let d = Names::decode(&fact).unwrap();
        assert_eq!(
            (d.anchor, d.cwd, d.test_path, d.ups, d.overflow),
            (Some(2), None, Some(9), 1, false)
        );
        assert_eq!(
            d.names().collect::<Vec<_>>(),
            [
                (3, "fixtures/a.json", None),
                (7, "scripts/build.js", None),
                (7, "dist/app", None),
                (7, "x", None)
            ]
        );
        let mut c = Collector::new();
        c.string("/docs/configuration\u{1}", false, 1);
        c.string("docs/", false, 2);
        let fact = c.finish().encode();
        assert_eq!(fact, "names:0,0,0,0,0\n1\tdocs\tconfiguration*\n2\tdocs");
        assert_eq!(
            Names::decode(&fact).unwrap().names().collect::<Vec<_>>(),
            [(1, "docs", Some("configuration*")), (2, "docs", None)]
        );
        // With offsets: the first and the last string of each name.
        let mut c = Collector::new();
        for (at, line, text) in [(10, 1, "a/b.json"), (40, 2, "c/d"), (90, 5, "a/b.json")] {
            c.at = Some(at);
            c.string(text, false, line);
        }
        let fact = c.finish().encode();
        assert_eq!(fact, "names:0,0,0,0,0\n1@10-90\ta/b.json\n2@40\tc/d");
        let d = Names::decode(&fact).unwrap();
        assert_eq!(
            d.shapes()
                .map(|(l, s, _)| (line_and_span(l), s))
                .collect::<Vec<_>>(),
            [
                ((1, Some((10, 90))), "a/b.json"),
                ((2, Some((40, 40))), "c/d")
            ]
        );
        assert_eq!(d.names().map(|n| n.0).collect::<Vec<_>>(), [1, 2]);
        // A name whose string climbs out of where it starts is marked, with or without
        // offsets, and the mark is not part of the line.
        let mut c = Collector::new();
        c.string("../shared/a.json", false, 4);
        c.at = Some(70);
        c.string("x/../../y/b.json", false, 6);
        c.string("x/../y/c.json", false, 8);
        let fact = c.finish().encode();
        assert_eq!(
            fact,
            "names:0,0,0,4,0\n4^\tshared/a.json\n6@70^\ty/b.json\n8@70\ty/c.json"
        );
        let d = Names::decode(&fact).unwrap();
        assert_eq!(
            d.shapes()
                .map(|(l, s, _)| (line_and_span(l), climbs(l), s))
                .collect::<Vec<_>>(),
            [
                ((4, None), true, "shared/a.json"),
                ((6, Some((70, 70))), true, "y/b.json"),
                ((8, Some((70, 70))), false, "y/c.json")
            ]
        );
        assert!(climbs_out("../a") && climbs_out("a/../../b") && climbs_out(".."));
        assert!(!climbs_out("a/../b") && !climbs_out("./a/b") && !climbs_out("/a"));
        assert!(Names::decode("env:{}").is_none());
        let none = Names::default().encode();
        let empty = Names::decode(&none).unwrap();
        assert!(empty.is_empty() && empty.names().next().is_none());
    }

    #[test]
    fn names_that_climb_from_the_working_directory_round_trip() {
        let mut c = Collector::new();
        c.at = Some(30);
        let a = c.word_at("../../a/b.json", false, 2).unwrap();
        c.mark_climbs_from_cwd(a, 2);
        // The largest climb of the strings with this name is kept.
        c.at = Some(60);
        let again = c.word_at("../../../../a/b.json", false, 5).unwrap();
        assert_eq!(again, a);
        c.mark_climbs_from_cwd(a, 4);
        c.mark_climbs_from_cwd(a, 1);
        // A name that also climbs from somewhere else is marked that way only.
        let b = c.word_at("../c/d", false, 7).unwrap();
        c.mark_climbs_from_cwd(b, 1);
        c.mark_climbs(b);
        let fact = c.finish().encode();
        assert_eq!(fact, "names:0,0,0,0,0\n2@30-60>4\ta/b.json\n7@60^\tc/d");
        let d = Names::decode(&fact).unwrap();
        assert_eq!(
            d.shapes()
                .map(|(l, s, _)| (line_and_span(l), climbs(l), climbs_from_cwd(l), s))
                .collect::<Vec<_>>(),
            [
                ((2, Some((30, 60))), false, 4, "a/b.json"),
                ((7, Some((60, 60))), true, 0, "c/d")
            ]
        );
        let moved = Names {
            moves_base: true,
            ..Names::default()
        };
        assert!(!moved.is_empty());
        assert_eq!(moved.encode(), "names:0,0,0,0,0,1");
        assert!(Names::decode("names:0,0,0,0,0,1").unwrap().moves_base);
        assert!(!Names::decode("names:0,0,0,0,0").unwrap().moves_base);
        let changed = Names {
            chdir: true,
            ..Names::default()
        };
        assert!(!changed.is_empty());
        assert_eq!(changed.encode(), "names:0,0,0,0,0,3");
        let d = Names::decode("names:0,0,0,0,0,3").unwrap();
        assert!(d.moves_base && d.chdir);
        assert!(!Names::decode("names:0,0,0,0,0,1").unwrap().chdir);
        assert_eq!(climbs_from_cwd("12"), 0);
        assert_eq!(climbs_from_cwd("12>3"), 3);
        assert_eq!(line_and_span("12>3"), (12, None));
        assert_eq!(climb_of("../../a/b"), (2, vec!["a", "b"]));
        assert_eq!(climb_of("a/b/../../../x/y"), (1, vec!["x", "y"]));
        assert_eq!(climb_of("./../x/y/../z"), (1, vec!["x", "z"]));
        assert_eq!(climb_of("a/../b"), (0, vec!["b"]));
    }

    #[test]
    fn kinds() {
        assert_eq!(
            shape_of("fixtures/a.json", false),
            Some(("fixtures/a.json".into(), NameKind::Path))
        );
        assert_eq!(
            shape_of("./data", false),
            Some(("data".into(), NameKind::Path))
        );
        assert_eq!(
            shape_of("schema.sql", false),
            Some(("schema.sql".into(), NameKind::File))
        );
        assert_eq!(
            shape_of("fixtures", true),
            Some(("fixtures".into(), NameKind::Word))
        );
        assert_eq!(shape_of("fixtures", false), None);
        assert_eq!(shape_of("a:b/c", false), None);
        assert_eq!(shape_of("1.5", false), None);
    }

    #[test]
    fn rests() {
        let rest = |v: &str| pattern_of(v, false).map(|(s, r, _)| (s, r));
        let some = |s: &str, r: &str| Some((s.to_owned(), Some(r.to_owned())));
        let none = |s: &str| Some((s.to_owned(), None));
        // What follows the first hole is kept as long as it can be checked.
        assert_eq!(rest("fixtures/\u{1}.json"), some("fixtures", "*.json"));
        assert_eq!(
            rest("/docs/configuration\u{1}"),
            some("docs", "configuration*")
        );
        assert_eq!(rest("/services/\u{1}/apply"), some("services", "*/apply"));
        assert_eq!(
            rest("\u{1}/v2/providers/\u{1}/services/\u{1}/apply"),
            some("v2/providers", "*/services/*/apply")
        );
        assert_eq!(rest("src/**/*.test.ts"), some("src", "*/*.test.ts"));
        // A brace group is not checked.
        assert_eq!(rest("data/*.{json"), none("data"));
        assert_eq!(rest("a/pre-\u{1}-post/b"), some("a", "pre-*"));
        // A hole at the end, or only holes, is no rest.
        assert_eq!(rest("fixtures/\u{1}"), none("fixtures"));
        assert_eq!(rest("fixtures/\u{1}/\u{1}"), none("fixtures"));
        // `..` after a hole: the path leaves what was spelled; a new shape starts.
        assert_eq!(rest("a/\u{1}/../b/c"), none("b/c"));
        // No hole, no rest.
        assert_eq!(rest("fixtures/a.json"), none("fixtures/a.json"));
    }

    #[test]
    fn data_files() {
        let n = scan_json(
            br#"{"routes": [{"module": "svc/handlers/get", "n": 1}],
 "main": "dist\/index.js", "note": "see docs/guide.md\nand more"}"#,
        );
        let got: Vec<(&str, u32)> = n.names.iter().map(|n| (&*n.shape, n.line)).collect();
        assert_eq!(
            got,
            [
                ("svc/handlers/get", 1),
                ("dist/index.js", 2),
                ("docs/guide.md", 2)
            ]
        );
        let n = scan_text(
            b"seed:\n  file: db/seed.sql\n  dirs: [fixtures/a, 'fixtures/b']\n# see ../docs/x.md\nname: plain\n",
        );
        let got: Vec<(&str, u32)> = n.names.iter().map(|n| (&*n.shape, n.line)).collect();
        assert_eq!(
            got,
            [
                ("db/seed.sql", 2),
                ("fixtures/a", 3),
                ("fixtures/b", 3),
                ("docs/x.md", 4)
            ]
        );
        assert_eq!(n.ups, 1);
    }

    /// A string of a JSON file names the path a JSON reader sees: an escaped
    /// letter is the letter, `\u002f` a separator, `\/` stays one, and a pair
    /// of surrogates is one character, not text that resembles a path.
    #[test]
    fn data_files_decode_json_escapes() {
        let names = |n: &Names| -> Vec<(String, u32)> {
            n.names
                .iter()
                .map(|n| (n.shape.to_string(), n.line))
                .collect()
        };
        let plain = scan_json(br#"{"module": "fixtures/handlers/get", "main": "dist/index.js"}"#);
        let escaped = scan_json(
            br#"{"module": "\u0066ixtures\u002Fhandlers\u002Fget", "main": "dist\/index.js"}"#,
        );
        assert_eq!(names(&escaped), names(&plain));
        // A surrogate pair is one character no segment of a path holds, and a
        // lone surrogate is no character: the words after it are still names.
        let n = scan_json(br#"{"pair": "\ud83d\ude00x/a.json", "lone": "\ud800x/b.json"}"#);
        assert_eq!(names(&n), [("x/b.json".to_owned(), 1)]);
        // An escape a JSON reader rejects holds no character of a path, so it
        // separates words; it is read no further than its `\u`, so its digits
        // are text and the strings after it are still names.
        let n = scan_json(
            br#"{"bad": "configs\u00zz/x.json", "b": "handlers/get.sql", "c": "fixtures/c.json"}"#,
        );
        assert_eq!(
            names(&n),
            [
                ("00zz/x.json".to_owned(), 1),
                ("handlers/get.sql".to_owned(), 1),
                ("fixtures/c.json".to_owned(), 1)
            ]
        );
    }

    #[test]
    fn anchored_entries_round_trip() {
        let mut c = Collector::new();
        c.string("fixtures/a.json", false, 3);
        let mut n = c.finish();
        n.anchored = vec![
            Anchored {
                cwd: false,
                line: 4,
                rel: "../..".into(),
                pattern: ".env*".into(),
                conditional: false,
                raised: false,
            },
            Anchored {
                cwd: true,
                line: 5,
                rel: "".into(),
                pattern: EVERYTHING_BELOW.into(),
                conditional: true,
                raised: false,
            },
            Anchored {
                cwd: false,
                line: 6,
                rel: "../fixtures".into(),
                pattern: EVERYTHING_BELOW.into(),
                conditional: false,
                raised: true,
            },
        ];
        let fact = n.encode();
        assert_eq!(
            fact,
            "names:0,0,0,0,0\n3\tfixtures/a.json\n@L\t4\t../..\t.env*\n@C?\t5\t\t**\n@L!\t6\t../\
             fixtures\t**"
        );
        let d = Names::decode(&fact).unwrap();
        assert_eq!(
            d.names().collect::<Vec<_>>(),
            [(3, "fixtures/a.json", None)]
        );
        assert_eq!(d.anchored().collect::<Vec<_>>(), n.anchored);
        // The same names under the other tag.
        let tests = n.encode_as(TEST_TAG);
        assert!(Names::decode(&tests).is_none());
        assert_eq!(
            decode_as(&tests, TEST_TAG)
                .unwrap()
                .anchored()
                .collect::<Vec<_>>(),
            n.anchored
        );
        // Entries alone are not nothing.
        let only = Names {
            anchored: n.anchored.clone(),
            ..Names::default()
        };
        assert!(!only.is_empty());
        assert!(!Names::decode(&only.encode()).unwrap().is_empty());
    }
}
