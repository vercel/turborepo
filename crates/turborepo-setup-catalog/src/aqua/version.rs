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
        let mut chunks = vec![
            MChunk::Digits(self.major),
            MChunk::Digits(self.minor),
            MChunk::Digits(self.patch),
        ];
        if let Some(pre) = &self.pre {
            chunks.extend(pre.0.iter().cloned().map(MChunk::from_chunk));
        }
        Mess { chunks }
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
                    Last::Numeric(n) | Last::Rc(n, _, _) | Last::Post(n, _) => {
                        self.patch.cmp(&n)
                    }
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
                    None => self.to_mess().cmp(other),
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
                .zip(&other.chunks)
                .all(|(a, b)| a == b);
            let last_good = match (&self.last, &other.last) {
                (Last::Alphanum(_), Last::Alphanum(_)) => true,
                (Last::Numeric(a), Last::Numeric(b)) => b >= a,
                (Last::Rc(a, _, _), Last::Rc(b, _, _)) => b >= a,
                (Last::Post(a, _), Last::Post(b, _)) => b >= a,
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
        let mut chunks: Vec<MChunk> = self.chunks.iter().cloned().map(MChunk::from_chunk).collect();
        chunks.push(match &self.last {
            Last::Numeric(n) => MChunk::Digits(*n),
            Last::Rc(n, s, p) => MChunk::Plain(format!("{n}{s}{p}")),
            Last::Post(n, s) => MChunk::Plain(format!("{n}{s}")),
            Last::Alphanum(s) => MChunk::Plain(s.clone()),
        });
        if let Some(release) = &self.release {
            chunks.extend(release.0.iter().cloned().map(MChunk::from_chunk));
        }
        Mess { chunks }
    }

    fn cmp_mess(&self, other: &Mess) -> Ordering {
        if self.epoch.unwrap_or(0) > 0 && other.nth(0).is_none() {
            return Greater;
        }
        for n in 0.. {
            match (self.nth(n), other.nth(n)) {
                (Some(a), Some(b)) => match a.cmp(&b) {
                    Equal => continue,
                    ord => return ord,
                },
                _ => return self.to_mess().cmp(other),
            }
        }
        Equal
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

#[derive(Clone, Debug, PartialEq, Eq)]
enum MChunk {
    Digits(u32),
    Rev(u32),
    Plain(String),
}

impl MChunk {
    fn from_chunk(chunk: Chunk) -> Self {
        match chunk {
            Chunk::Numeric(n) => MChunk::Digits(n),
            Chunk::Alphanum(s) => {
                if let Some(rest) = s.strip_prefix('r')
                    && let Ok(n) = rest.parse::<u32>()
                {
                    return MChunk::Rev(n);
                }
                if let Ok(n) = s.parse::<u32>() {
                    return MChunk::Digits(n);
                }
                MChunk::Plain(s)
            }
        }
    }

    fn text(&self) -> String {
        match self {
            MChunk::Digits(n) | MChunk::Rev(n) => n.to_string(),
            MChunk::Plain(s) => s.clone(),
        }
    }

    fn cmp_chunk(&self, other: &Self) -> Ordering {
        match (self, other) {
            (MChunk::Digits(a), MChunk::Digits(b)) => a.cmp(b),
            (MChunk::Rev(a), MChunk::Rev(b)) => a.cmp(b),
            (MChunk::Digits(_), MChunk::Rev(_)) => Greater,
            (MChunk::Rev(_), MChunk::Digits(_)) => Less,
            _ => self.text().cmp(&other.text()),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Mess {
    chunks: Vec<MChunk>,
}

impl Mess {
    fn parse(s: &str) -> Option<Self> {
        if s.is_empty() {
            return None;
        }
        let mut chunks = Vec::new();
        let mut start = 0;
        for (i, c) in s.char_indices() {
            if !c.is_ascii_alphanumeric() {
                if i == start {
                    return None;
                }
                let part = &s[start..i];
                if part.is_empty() {
                    return None;
                }
                chunks.push(MChunk::from_chunk(parse_chunk_part(part)));
                start = i + c.len_utf8();
            }
        }
        if start < s.len() {
            chunks.push(MChunk::from_chunk(parse_chunk_part(&s[start..])));
        } else if chunks.is_empty() {
            return None;
        }
        Some(Self { chunks })
    }

    fn nth(&self, n: usize) -> Option<u32> {
        self.chunks.get(n).and_then(|c| match c {
            MChunk::Digits(v) => Some(*v),
            _ => None,
        })
    }

    fn cmp_mess(&self, other: &Self) -> Ordering {
        for (a, b) in self.chunks.iter().zip(&other.chunks) {
            match a.cmp_chunk(b) {
                Equal => {}
                ord => return ord,
            }
        }
        self.chunks.len().cmp(&other.chunks.len())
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
        Mess::parse(s).map(Versioning::Complex)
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
    let end = s
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(s.len());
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
        if text
            .chars()
            .any(|c| c.is_ascii_alphabetic() || c == '-')
        {
            return Some((Chunk::Alphanum(text.to_owned()), &s[end..]));
        }
    }
    let (n, rest) = unsigned(s)?;
    Some((Chunk::Numeric(n), rest))
}

fn parse_chunk_part(part: &str) -> Chunk {
    parse_chunk(part)
        .filter(|(_, rest)| rest.is_empty())
        .map(|(chunk, _)| chunk)
        .unwrap_or_else(|| Chunk::Alphanum(part.to_owned()))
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
    if rest.starts_with('+') {
        let (_, after) = parse_meta(rest)?;
        rest = after;
    }
    rest.is_empty().then_some(SemVer {
        major,
        minor,
        patch,
        pre,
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
    if rest.starts_with('+') {
        let (_, after) = parse_meta(rest)?;
        rest = after;
    }
    rest.is_empty().then_some(Version {
        epoch,
        chunks,
        last,
        release,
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
