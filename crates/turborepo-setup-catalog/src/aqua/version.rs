//! A compact implementation of the version parsing and ordering that aqua's
//! constraints use, matching the `versions` crate closely enough for registry
//! evaluation without its dependency footprint.

use std::cmp::Ordering::{self, Equal, Greater, Less};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Chunk {
    Numeric(u32),
    Alphanum(String),
}

impl Chunk {
    fn single_digit(&self) -> Option<u32> {
        match self {
            Chunk::Numeric(n) => Some(*n),
            Chunk::Alphanum(_) => None,
        }
    }

    fn single_digit_lenient(&self) -> Option<u32> {
        match self {
            Chunk::Numeric(n) => Some(*n),
            Chunk::Alphanum(s) => unsigned(s).map(|(n, _)| n),
        }
    }

    fn single_digit_lenient_post(&self) -> Option<u32> {
        match self {
            Chunk::Numeric(n) => Some(*n),
            Chunk::Alphanum(s) => {
                let mut chars = s.chars();
                let first = chars.next()?;
                first
                    .is_ascii_alphabetic()
                    .then(|| unsigned(chars.as_str()).map(|(n, _)| n))
                    .flatten()
            }
        }
    }

    fn cmp_semver(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Chunk::Numeric(a), Chunk::Numeric(b)) => a.cmp(b),
            (Chunk::Numeric(_), Chunk::Alphanum(_)) => Less,
            (Chunk::Alphanum(_), Chunk::Numeric(_)) => Greater,
            (Chunk::Alphanum(a), Chunk::Alphanum(b)) => a.cmp(b),
        }
    }

    fn cmp_lenient(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Chunk::Numeric(a), Chunk::Numeric(b)) => a.cmp(b),
            (a @ Chunk::Alphanum(x), b @ Chunk::Alphanum(y)) => {
                match (x.chars().next(), y.chars().next()) {
                    (Some(xc), Some(yc)) if xc.is_ascii_alphabetic() && xc == yc => {
                        match (a.single_digit_lenient_post(), b.single_digit_lenient_post()) {
                            (Some(m), Some(n)) => m.cmp(&n),
                            _ => x.cmp(y),
                        }
                    }
                    (Some(xc), Some(yc)) if xc.is_ascii_digit() && yc.is_ascii_digit() => {
                        match (a.single_digit_lenient(), b.single_digit_lenient()) {
                            (Some(m), Some(n)) => m.cmp(&n),
                            _ => x.cmp(y),
                        }
                    }
                    _ => x.cmp(y),
                }
            }
            (Chunk::Numeric(n), b @ Chunk::Alphanum(_)) => match b.single_digit_lenient() {
                None => Greater,
                Some(m) => match n.cmp(&m) {
                    Equal => Greater,
                    ord => ord,
                },
            },
            (a @ Chunk::Alphanum(_), Chunk::Numeric(n)) => match a.single_digit_lenient() {
                None => Less,
                Some(m) => match m.cmp(n) {
                    Equal => Less,
                    ord => ord,
                },
            },
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Last {
    Numeric(u32),
    Rc(u32, String, u32),
    Post(u32, String),
    Alphanum(String),
}

impl Last {
    fn from_chunk(chunk: Chunk) -> Self {
        match chunk {
            Chunk::Numeric(n) => Last::Numeric(n),
            Chunk::Alphanum(s) => parse_rc_or_post(&s).unwrap_or(Last::Alphanum(s)),
        }
    }

    fn numeric(&self) -> Option<u32> {
        match self {
            Last::Numeric(n) | Last::Rc(n, _, _) | Last::Post(n, _) => Some(*n),
            Last::Alphanum(_) => None,
        }
    }

    fn cmp_last(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Last::Numeric(a), Last::Numeric(b)) => a.cmp(b),
            (Last::Numeric(a), Last::Rc(b, _, _)) => match a.cmp(b) {
                Equal => Greater,
                ord => ord,
            },
            (Last::Numeric(a), Last::Post(b, _)) => match a.cmp(b) {
                Equal => Greater,
                ord => ord,
            },
            (Last::Numeric(_), Last::Alphanum(_)) => Greater,
            (Last::Rc(a, s, b), Last::Rc(x, t, y)) => match a.cmp(x) {
                Equal => match s.cmp(t) {
                    Equal => b.cmp(y),
                    ord => ord,
                },
                ord => ord,
            },
            (Last::Rc(a, _, _), Last::Numeric(b)) => match a.cmp(b) {
                Equal => Less,
                ord => ord,
            },
            (Last::Rc(a, s, _), Last::Post(b, t)) => match a.cmp(b) {
                Equal => s.cmp(t),
                ord => ord,
            },
            (Last::Rc(_, _, _), Last::Alphanum(_)) => Greater,
            (Last::Post(a, s), Last::Rc(b, t, _)) => match a.cmp(b) {
                Equal => s.cmp(t),
                ord => ord,
            },
            (Last::Post(a, _), Last::Numeric(b)) => match a.cmp(b) {
                Equal => Less,
                ord => ord,
            },
            (Last::Post(a, s), Last::Post(b, t)) => match a.cmp(b) {
                Equal => s.cmp(t),
                ord => ord,
            },
            (Last::Post(_, _), Last::Alphanum(_)) => Greater,
            (Last::Alphanum(_), Last::Numeric(_)) => Less,
            (Last::Alphanum(_), Last::Rc(_, _, _)) => Less,
            (Last::Alphanum(_), Last::Post(_, _)) => Less,
            (Last::Alphanum(a), Last::Alphanum(b)) => a.cmp(b),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Release(Vec<Chunk>);

impl Release {
    fn cmp_release(&self, other: &Self) -> Ordering {
        for (a, b) in self.0.iter().zip(&other.0) {
            match a.cmp_semver(b) {
                Equal => {}
                ord => return ord,
            }
        }
        self.0.len().cmp(&other.0.len())
    }
}

#[derive(Clone, Debug)]
pub(crate) struct SemVer {
    major: u32,
    minor: u32,
    patch: u32,
    pre: Option<Release>,
    meta: Option<String>,
}

impl PartialEq for SemVer {
    fn eq(&self, other: &Self) -> bool {
        self.major == other.major
            && self.minor == other.minor
            && self.patch == other.patch
            && self.pre == other.pre
    }
}

impl Eq for SemVer {}

impl SemVer {
    fn cmp_semver(&self, other: &Self) -> Ordering {
        (self.major, self.minor, self.patch)
            .cmp(&(other.major, other.minor, other.patch))
            .then_with(|| match (&self.pre, &other.pre) {
                (None, None) => Equal,
                (None, _) => Greater,
                (_, None) => Less,
                (Some(a), Some(b)) => a.cmp_release(b),
            })
    }

    fn matches_tilde(&self, other: &Self) -> bool {
        self.major == other.major && self.minor == other.minor && other.patch >= self.patch
    }

    fn matches_caret(&self, other: &Self) -> bool {
        if self.major == 0 && other.major == 0 {
            if self.minor == 0 && other.minor == 0 {
                other.patch == self.patch
            } else {
                other.minor == self.minor && other.patch >= self.patch
            }
        } else {
            other.major == self.major
                && (other.minor > self.minor
                    || (other.minor >= self.minor && other.patch >= self.patch))
        }
    }

    fn to_mess(&self) -> Mess {
        let chunks = vec![
            MChunk::Digits(self.major, self.major.to_string()),
            MChunk::Digits(self.minor, self.minor.to_string()),
            MChunk::Digits(self.patch, self.patch.to_string()),
        ];
        let rel = self
            .pre
            .as_ref()
            .map(|release| release.0.iter().map(chunk_to_mchunk).collect());
        let meta = self
            .meta
            .as_ref()
            .map(|meta| vec![MChunk::Plain(meta.clone())]);
        let next = match (rel, meta) {
            (None, None) => None,
            (None, Some(chunks)) => Some((Sep::Plus, Box::new(Mess { chunks, next: None }))),
            (Some(chunks), None) => Some((Sep::Hyphen, Box::new(Mess { chunks, next: None }))),
            (Some(chunks), Some(meta)) => Some((
                Sep::Hyphen,
                Box::new(Mess {
                    chunks,
                    next: Some((
                        Sep::Plus,
                        Box::new(Mess {
                            chunks: meta,
                            next: None,
                        }),
                    )),
                }),
            )),
        };
        Mess { chunks, next }
    }

    fn cmp_version(&self, other: &Version) -> Ordering {
        if other.epoch.unwrap_or(0) > 0 {
            return Less;
        }
        match other.nth(0).map(|x| self.major.cmp(&x)) {
            None => Greater,
            Some(ord) if ord != Equal => ord,
            Some(_) => match other.nth(1).map(|x| self.minor.cmp(&x)) {
                None => Greater,
                Some(ord) if ord != Equal => ord,
                Some(_) if other.chunks.len() == 2 => match other.last {
                    Last::Numeric(n) | Last::Rc(n, _, _) | Last::Post(n, _) => self.patch.cmp(&n),
                    Last::Alphanum(_) => Greater,
                },
                Some(_) => match other.nth(2).map(|x| self.patch.cmp(&x)) {
                    None => Greater,
                    Some(ord) if ord != Equal => ord,
                    Some(_) if other.chunks.len() == 3 => match other.last {
                        Last::Numeric(_) | Last::Rc(_, _, _) | Last::Post(_, _) => Less,
                        Last::Alphanum(_) => Greater,
                    },
                    Some(_) => match other.chunks.get(3) {
                        Some(Chunk::Alphanum(_)) => Greater,
                        Some(Chunk::Numeric(_)) => Less,
                        None => option_release_cmp(&self.pre, &other.release),
                    },
                },
            },
        }
    }

    fn cmp_mess(&self, other: &Mess) -> Ordering {
        match other.nth(0).map(|x| self.major.cmp(&x)) {
            None => self.to_mess().cmp(other),
            Some(ord) if ord != Equal => ord,
            Some(_) => match other.nth(1).map(|x| self.minor.cmp(&x)) {
                None => self.to_mess().cmp(other),
                Some(ord) if ord != Equal => ord,
                Some(_) => match other.nth(2).map(|x| self.patch.cmp(&x)) {
                    Some(ord) if ord != Equal => ord,
                    Some(_) => self.to_mess().cmp(other),
                    None => match other.nth_chunk(2).and_then(|c| c.single_digit_lenient()) {
                        None => self.to_mess().cmp(other),
                        Some(patch) => match self.patch.cmp(&patch) {
                            Greater => Greater,
                            Less => Less,
                            Equal => Greater,
                        },
                    },
                },
            },
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Version {
    epoch: Option<u32>,
    chunks: Vec<Chunk>,
    last: Last,
    release: Option<Release>,
    meta: Option<String>,
}

impl Version {
    fn nth(&self, n: usize) -> Option<u32> {
        if n == self.chunks.len() {
            self.last.numeric()
        } else {
            self.chunks.get(n).and_then(Chunk::single_digit)
        }
    }

    fn cmp_with_last(longer: &Self, shorter: &Self) -> Ordering {
        let len_shorter = shorter.chunks.len();
        let (main, rest) = longer.chunks.split_at(len_shorter);
        match chunks_cmp(main, &shorter.chunks) {
            Equal => match Last::from_chunk(rest[0].clone()).cmp_last(&shorter.last) {
                Equal => Greater,
                ord => ord,
            },
            ord => ord,
        }
    }

    fn matches_tilde(&self, other: &Self) -> bool {
        if self.chunks.len() != other.chunks.len() {
            false
        } else {
            let inits_equal = self
                .chunks
                .iter()
                .rev()
                .skip(1)
                .rev()
                .zip(other.chunks.iter().rev().skip(1).rev())
                .all(|(a, b)| a == b);
            let last_good = match (self.chunks.last(), other.chunks.last()) {
                (Some(Chunk::Alphanum(_)), Some(Chunk::Alphanum(_))) => true,
                (Some(Chunk::Numeric(a)), Some(Chunk::Numeric(b))) => b >= a,
                _ => false,
            };
            inits_equal && last_good
        }
    }

    fn matches_caret(&self, other: &Self) -> bool {
        let mut got_first_nonzero = false;
        for (v1, v2) in self.chunks.iter().zip(&other.chunks) {
            if !got_first_nonzero {
                if !v1.single_digit().is_some_and(|n| n == 0) {
                    got_first_nonzero = true;
                    if v1 != v2 {
                        return false;
                    }
                }
            } else if v2.cmp_lenient(v1) == Less {
                return false;
            }
        }
        true
    }

    fn cmp_version(&self, other: &Self) -> Ordering {
        match self.epoch.unwrap_or(0).cmp(&other.epoch.unwrap_or(0)) {
            Equal => {
                let len_self = self.chunks.len();
                let len_other = other.chunks.len();
                let body = if len_self == len_other {
                    chunks_cmp(&self.chunks, &other.chunks)
                        .then_with(|| self.last.cmp_last(&other.last))
                } else if len_self > len_other {
                    Version::cmp_with_last(self, other)
                } else {
                    Version::cmp_with_last(other, self).reverse()
                };
                body.then_with(|| option_release_cmp(&self.release, &other.release))
            }
            ord => ord,
        }
    }

    fn to_mess(&self) -> Mess {
        match self.epoch {
            None => self.to_mess_continued(),
            Some(e) => {
                let chunks = vec![MChunk::Digits(e, e.to_string())];
                let next = Some((Sep::Colon, Box::new(self.to_mess_continued())));
                Mess { chunks, next }
            }
        }
    }

    fn to_mess_continued(&self) -> Mess {
        let mut chunks: Vec<_> = self.chunks.iter().map(chunk_to_mchunk).collect();
        chunks.push(last_to_mchunk(&self.last));
        let next = self.release.as_ref().map(|release| {
            let chunks = release.0.iter().map(chunk_to_mchunk).collect();
            (Sep::Hyphen, Box::new(Mess { chunks, next: None }))
        });
        Mess { chunks, next }
    }

    fn cmp_mess(&self, other: &Mess) -> Ordering {
        match self.epoch {
            Some(e) if e > 0 && other.chunks.len() == 1 => match &other.next {
                None => Greater,
                Some((Sep::Colon, next)) => match other.nth(0) {
                    None => Greater,
                    Some(me) => match e.cmp(&me) {
                        Equal => Version::cmp_mess_continued(self, next),
                        ord => ord,
                    },
                },
                Some(_) => Greater,
            },
            Some(e) if e > 0 => Greater,
            _ => Version::cmp_mess_continued(self, other),
        }
    }

    fn cmp_mess_continued(&self, other: &Mess) -> Ordering {
        (0..)
            .find_map(
                |n| match self.nth(n).and_then(|x| other.nth(n).map(|y| x.cmp(&y))) {
                    None => Some(self.to_mess().cmp(other)),
                    Some(Equal) => None,
                    Some(ord) => Some(ord),
                },
            )
            .unwrap_or_else(|| self.to_mess().cmp(other))
    }
}

fn option_release_cmp(a: &Option<Release>, b: &Option<Release>) -> Ordering {
    match (a, b) {
        (None, None) => Equal,
        (None, Some(_)) => Less,
        (Some(_), None) => Greater,
        (Some(x), Some(y)) => x.cmp_release(y),
    }
}

fn chunks_cmp(a: &[Chunk], b: &[Chunk]) -> Ordering {
    for (x, y) in a.iter().zip(b) {
        match x.cmp_lenient(y) {
            Equal => {}
            ord => return ord,
        }
    }
    a.len().cmp(&b.len())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Sep {
    Colon,
    Hyphen,
    Plus,
    Underscore,
    Tilde,
}

impl Sep {
    fn of(c: char) -> Option<Self> {
        Some(match c {
            ':' => Self::Colon,
            '-' => Self::Hyphen,
            '+' => Self::Plus,
            '_' => Self::Underscore,
            '~' => Self::Tilde,
            _ => return None,
        })
    }
}

fn chunk_to_mchunk(chunk: &Chunk) -> MChunk {
    match chunk {
        Chunk::Numeric(n) => MChunk::Digits(*n, n.to_string()),
        Chunk::Alphanum(s) => MChunk::Plain(s.clone()),
    }
}

fn last_to_mchunk(last: &Last) -> MChunk {
    match last {
        Last::Numeric(n) => MChunk::Digits(*n, n.to_string()),
        Last::Rc(n, s, p) => MChunk::Plain(format!("{n}{s}{p}")),
        Last::Post(n, s) => MChunk::Plain(format!("{n}{s}")),
        Last::Alphanum(s) => MChunk::Plain(s.clone()),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum MChunk {
    Digits(u32, String),
    Rev(u32, String),
    Plain(String),
}

impl MChunk {
    fn parse(i: &str) -> Option<(Self, &str)> {
        let is_delimiter = |rest: &str| {
            rest.is_empty()
                || rest.starts_with('.')
                || rest.starts_with(|c: char| Sep::of(c).is_some())
        };
        if let Some(digits) = digits_run(i) {
            let end = digits.len();
            if let Ok(value) = digits.parse::<u32>() {
                let rest = &i[end..];
                if is_delimiter(rest) {
                    return Some((MChunk::Digits(value, digits.to_owned()), rest));
                }
            }
        }
        if let Some(after_r) = i.strip_prefix('r')
            && let Some(digits) = digits_run(after_r)
        {
            let end = 1 + digits.len();
            if let Ok(value) = digits.parse::<u32>() {
                let rest = &i[end..];
                if is_delimiter(rest) {
                    return Some((MChunk::Rev(value, format!("r{digits}")), rest));
                }
            }
        }
        let end = i
            .find(|c: char| !c.is_ascii_alphanumeric())
            .unwrap_or(i.len());
        if end > 0 {
            return Some((MChunk::Plain(i[..end].to_owned()), &i[end..]));
        }
        None
    }

    fn text(&self) -> &str {
        match self {
            MChunk::Digits(_, text) | MChunk::Rev(_, text) | MChunk::Plain(text) => text,
        }
    }

    fn cmp_chunk(&self, other: &Self) -> Ordering {
        match (self, other) {
            (MChunk::Digits(a, _), MChunk::Digits(b, _)) => a.cmp(b),
            (MChunk::Rev(a, _), MChunk::Rev(b, _)) => a.cmp(b),
            (MChunk::Digits(_, _), MChunk::Rev(_, _)) => Greater,
            (MChunk::Rev(_, _), MChunk::Digits(_, _)) => Less,
            _ => self.text().cmp(other.text()),
        }
    }
}

impl PartialOrd for MChunk {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for MChunk {
    fn cmp(&self, other: &Self) -> Ordering {
        self.cmp_chunk(other)
    }
}

fn digits_run(s: &str) -> Option<&str> {
    if !s.starts_with(|c: char| c.is_ascii_digit()) {
        return None;
    }
    let end = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    Some(&s[..end])
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Mess {
    chunks: Vec<MChunk>,
    next: Option<(Sep, Box<Mess>)>,
}

impl Mess {
    fn parse(s: &str) -> Option<(Self, &str)> {
        let (first, mut rest) = MChunk::parse(s)?;
        let mut chunks = vec![first];
        while let Some(after_dot) = rest.strip_prefix('.') {
            let Some((chunk, after)) = MChunk::parse(after_dot) else {
                break;
            };
            chunks.push(chunk);
            rest = after;
        }
        let mut next = None;
        if let Some(sep_char) = rest.chars().next()
            && let Some(sep) = Sep::of(sep_char)
        {
            let after_sep = &rest[sep_char.len_utf8()..];
            if let Some((mess, after)) = Mess::parse(after_sep) {
                next = Some((sep, Box::new(mess)));
                rest = after;
            }
        }
        Some((Self { chunks, next }, rest))
    }

    fn nth(&self, n: usize) -> Option<u32> {
        if let Some((Sep::Colon, next)) = self.next.as_ref() {
            next.nth(n)
        } else {
            self.chunks.get(n).and_then(|chunk| match chunk {
                MChunk::Digits(value, _) => Some(*value),
                _ => None,
            })
        }
    }

    fn nth_chunk(&self, n: usize) -> Option<Chunk> {
        let chunk = self.chunks.get(n)?.text();
        let (chunk, rest) = parse_chunk_no_hyphen(chunk)?;
        match rest {
            "" => Some(chunk),
            _ => None,
        }
    }

    fn cmp_mess(&self, other: &Self) -> Ordering {
        match self.chunks.cmp(&other.chunks) {
            Equal => {
                let a = self.next.as_ref().map(|(_, mess)| &**mess);
                let b = other.next.as_ref().map(|(_, mess)| &**mess);
                a.cmp(&b)
            }
            ord => ord,
        }
    }
}

impl PartialOrd for Mess {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Mess {
    fn cmp(&self, other: &Self) -> Ordering {
        self.cmp_mess(other)
    }
}

#[derive(Clone, Debug)]
pub(crate) enum Versioning {
    Ideal(SemVer),
    General(Version),
    Complex(Mess),
}

impl Versioning {
    pub(crate) fn parse(s: &str) -> Option<Self> {
        if let Some(v) = parse_semver(s) {
            return Some(Versioning::Ideal(v));
        }
        if let Some(v) = parse_version(s) {
            return Some(Versioning::General(v));
        }
        Mess::parse(s)
            .filter(|(_, rest)| rest.is_empty())
            .map(|(mess, _)| Versioning::Complex(mess))
    }

    pub(crate) fn nth(&self, n: usize) -> Option<u32> {
        match self {
            Versioning::Ideal(v) => match n {
                0 => Some(v.major),
                1 => Some(v.minor),
                2 => Some(v.patch),
                _ => None,
            },
            Versioning::General(v) => v.nth(n),
            Versioning::Complex(v) => v.nth(n),
        }
    }

    fn matches_tilde(&self, other: &Self) -> bool {
        match (self, other) {
            (Versioning::Ideal(a), Versioning::Ideal(b)) => a.matches_tilde(b),
            (Versioning::General(a), Versioning::General(b)) => a.matches_tilde(b),
            _ => false,
        }
    }

    fn matches_caret(&self, other: &Self) -> bool {
        match (self, other) {
            (Versioning::Ideal(a), Versioning::Ideal(b)) => a.matches_caret(b),
            (Versioning::General(a), Versioning::General(b)) => a.matches_caret(b),
            _ => false,
        }
    }

    fn cmp_versioning(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Versioning::Ideal(a), Versioning::Ideal(b)) => a.cmp_semver(b),
            (Versioning::General(a), Versioning::General(b)) => a.cmp_version(b),
            (Versioning::Complex(a), Versioning::Complex(b)) => a.cmp(b),
            (Versioning::Ideal(a), Versioning::General(b)) => a.cmp_version(b),
            (Versioning::General(a), Versioning::Ideal(b)) => b.cmp_version(a).reverse(),
            (Versioning::Ideal(a), Versioning::Complex(b)) => a.cmp_mess(b),
            (Versioning::Complex(a), Versioning::Ideal(b)) => b.cmp_mess(a).reverse(),
            (Versioning::General(a), Versioning::Complex(b)) => a.cmp_mess(b),
            (Versioning::Complex(a), Versioning::General(b)) => b.cmp_mess(a).reverse(),
        }
    }
}

impl PartialEq for Versioning {
    fn eq(&self, other: &Self) -> bool {
        matches!(
            (self, other),
            (Versioning::Ideal(a), Versioning::Ideal(b)) if a == b
        ) || matches!(
            (self, other),
            (Versioning::General(a), Versioning::General(b)) if a == b
        ) || matches!(
            (self, other),
            (Versioning::Complex(a), Versioning::Complex(b)) if a == b
        )
    }
}

impl Eq for Versioning {}

impl PartialOrd for Versioning {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Versioning {
    fn cmp(&self, other: &Self) -> Ordering {
        self.cmp_versioning(other)
    }
}

fn unsigned(s: &str) -> Option<(u32, &str)> {
    if !s.starts_with(|c: char| c.is_ascii_digit()) {
        return None;
    }
    if let Some(rest) = s.strip_prefix('0') {
        return Some((0, rest));
    }
    let end = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    let value = s[..end].parse::<u32>().ok()?;
    Some((value, &s[end..]))
}

fn parse_chunk_no_hyphen(s: &str) -> Option<(Chunk, &str)> {
    let end = s
        .find(|c: char| !c.is_ascii_alphanumeric())
        .unwrap_or(s.len());
    if end > 0 {
        let text = &s[..end];
        if text.chars().any(|c| c.is_ascii_alphabetic()) {
            return Some((Chunk::Alphanum(text.to_owned()), &s[end..]));
        }
    }
    let (n, rest) = unsigned(s)?;
    Some((Chunk::Numeric(n), rest))
}

fn parse_chunk(s: &str) -> Option<(Chunk, &str)> {
    let end = s
        .find(|c: char| !c.is_ascii_alphanumeric() && c != '-')
        .unwrap_or(s.len());
    if end > 0 {
        let text = &s[..end];
        if text.chars().any(|c| c.is_ascii_alphabetic() || c == '-') {
            return Some((Chunk::Alphanum(text.to_owned()), &s[end..]));
        }
    }
    let (n, rest) = unsigned(s)?;
    Some((Chunk::Numeric(n), rest))
}

fn parse_chunks(mut s: &str, without_hyphens: bool) -> Option<(Vec<Chunk>, &str)> {
    let mut chunks = Vec::new();
    loop {
        let parsed = if without_hyphens {
            parse_chunk_no_hyphen(s)
        } else {
            parse_chunk(s)
        };
        let (chunk, rest) = parsed?;
        chunks.push(chunk);
        s = rest;
        if let Some(rest) = s.strip_prefix('.') {
            s = rest;
            continue;
        }
        return Some((chunks, s));
    }
}

fn parse_release(s: &str) -> Option<(Release, &str)> {
    let s = s.strip_prefix('-')?;
    let (chunks, rest) = parse_chunks(s, false)?;
    Some((Release(chunks), rest))
}

fn parse_meta(s: &str) -> Option<(String, &str)> {
    let s = s.strip_prefix('+')?;
    let end = s
        .find(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '.')
        .unwrap_or(s.len());
    if end == 0 {
        return None;
    }
    Some((s[..end].to_owned(), &s[end..]))
}

fn parse_semver(s: &str) -> Option<SemVer> {
    let (major, rest) = unsigned(s)?;
    let (minor, rest) = unsigned(rest.strip_prefix('.')?)?;
    let (patch, mut rest) = unsigned(rest.strip_prefix('.')?)?;
    let pre = if rest.starts_with('-') {
        let (release, after) = parse_release(rest)?;
        rest = after;
        Some(release)
    } else {
        None
    };
    let meta = if rest.starts_with('+') {
        let (meta, after) = parse_meta(rest)?;
        rest = after;
        Some(meta)
    } else {
        None
    };
    rest.is_empty().then_some(SemVer {
        major,
        minor,
        patch,
        pre,
        meta,
    })
}

fn parse_version(s: &str) -> Option<Version> {
    let (epoch, rest) = if let Some((epoch, rest)) = unsigned(s) {
        match rest.strip_prefix(':') {
            Some(rest) => (Some(epoch), rest),
            None => (None, s),
        }
    } else {
        (None, s)
    };
    let (mut chunks, rest) = parse_chunks(rest, true)?;
    let last_chunk = chunks.pop()?;
    let last = Last::from_chunk(last_chunk);
    let mut rest = rest;
    let release = if rest.starts_with('-') {
        let (release, after) = parse_release(rest)?;
        rest = after;
        Some(release)
    } else {
        None
    };
    let meta = if rest.starts_with('+') {
        let (meta, after) = parse_meta(rest)?;
        rest = after;
        Some(meta)
    } else {
        None
    };
    rest.is_empty().then_some(Version {
        epoch,
        chunks,
        last,
        release,
        meta,
    })
}

fn parse_rc_or_post(s: &str) -> Option<Last> {
    if let Some((a, rest)) = unsigned(s) {
        let letters_end = rest
            .find(|c: char| !c.is_ascii_alphabetic())
            .unwrap_or(rest.len());
        if letters_end > 0 {
            let letters = &rest[..letters_end];
            let tail = &rest[letters_end..];
            if tail.is_empty() {
                return Some(Last::Post(a, letters.to_owned()));
            }
            if let Some((b, after)) = unsigned(tail)
                && after.is_empty()
            {
                return Some(Last::Rc(a, letters.to_owned(), b));
            }
        }
    }
    None
}

pub(crate) fn split_version_prefix(version: &str) -> (String, String) {
    let mut prev_char = None;
    for (i, c) in version.char_indices() {
        if c.is_ascii_digit()
            && (i == 0 || prev_char.is_some_and(|c| ['-', '_', '/', '.', 'v', 'V'].contains(&c)))
        {
            let (prefix, version) = version.split_at(i);
            return (prefix.into(), version.into());
        }
        prev_char = Some(c);
    }
    ("".into(), version.into())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Op {
    Exact,
    Greater,
    GreaterEq,
    Less,
    LessEq,
    Tilde,
    Caret,
    Wildcard,
}

pub(crate) struct Requirement {
    op: Op,
    version: Option<Versioning>,
    negated: bool,
}

impl Requirement {
    pub(crate) fn parse(s: &str) -> Option<Self> {
        if s == "*" {
            return Some(Self {
                op: Op::Wildcard,
                version: None,
                negated: false,
            });
        }
        let (op, negated, bound) = [
            (">=", Op::GreaterEq, false),
            ("<=", Op::LessEq, false),
            ("!=", Op::Exact, true),
            (">", Op::Greater, false),
            ("<", Op::Less, false),
            ("=", Op::Exact, false),
            ("~", Op::Tilde, false),
            ("^", Op::Caret, false),
        ]
        .into_iter()
        .find_map(|(prefix, op, negated)| {
            s.strip_prefix(prefix).map(|bound| (op, negated, bound))
        })?;
        Some(Self {
            op,
            version: Some(Versioning::parse(bound)?),
            negated,
        })
    }

    pub(crate) fn matches(&self, v: &Versioning) -> bool {
        let result = match self.op {
            Op::Wildcard => true,
            Op::Exact => self.version.as_ref().is_some_and(|bound| v == bound),
            Op::Greater => self.version.as_ref().is_some_and(|bound| v > bound),
            Op::GreaterEq => self.version.as_ref().is_some_and(|bound| v >= bound),
            Op::Less => self.version.as_ref().is_some_and(|bound| v < bound),
            Op::LessEq => self.version.as_ref().is_some_and(|bound| v <= bound),
            Op::Tilde => self
                .version
                .as_ref()
                .is_some_and(|bound| bound.matches_tilde(v)),
            Op::Caret => self
                .version
                .as_ref()
                .is_some_and(|bound| bound.matches_caret(v)),
        };
        result != self.negated
    }
}
