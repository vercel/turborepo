//! CRLF→LF normalization for file hashing.
//!
//! When `.gitattributes` marks a file as `text` or `text=auto`, git normalizes
//! CRLF line endings to LF in blob objects. This module replicates that
//! behavior so that turbo's file hashes match git's, regardless of whether
//! we're using the git code path or the manual (no-git) code path.
//!
//! # Known Limitations
//!
//! - Only the root `.gitattributes` is loaded. Nested per-directory
//!   `.gitattributes` files are not supported.
//! - The `eol=` attribute is not handled; only `text`, `text=auto`, `-text`,
//!   and `binary` are recognized.
//! - git skips `text=auto` conversion for a path whose indexed blob already
//!   contains CRLF (`has_crlf_in_index()` in convert.c). That rule needs the
//!   index blob and is not replicated here.

use std::io::{Read, Seek, SeekFrom};

use sha1::{Digest, Sha1};
use tracing::warn;
use turbopath::AbsoluteSystemPath;

use crate::OidHash;

/// How the `text` attribute is set for a given file path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TextAttr {
    /// `text` — always normalize CRLF→LF.
    Set,
    /// `text=auto` — normalize if the file content appears to be text.
    Auto,
    /// `-text` or `binary` — never normalize.
    Unset,
    /// Attribute not mentioned — don't normalize.
    Unspecified,
}

/// Loaded `.gitattributes` context for resolving per-file text attributes.
///
/// Only the root-level `.gitattributes` is loaded. Per-directory
/// `.gitattributes` files (e.g. `src/.gitattributes`) are not consulted.
pub(crate) struct GitAttrs {
    lines: Vec<AttrLine>,
}

/// Reusable scratch state for [`GitAttrs::resolve_text_attr_with`]. The
/// matcher is allocation-free, so this carries no state.
pub(crate) struct AttrOutcome;

struct AttrLine {
    pattern: AttrPattern,
    text: TextAttr,
}

struct AttrPattern {
    text: Vec<u8>,
    no_sub_dir: bool,
    absolute: bool,
    must_be_dir: bool,
}

impl AttrPattern {
    fn parse(mut pat: &[u8]) -> Option<Self> {
        if pat.is_empty() || pat[0] == b'!' {
            return None;
        }
        if pat[0] == b'\\' && matches!(pat.get(1), Some(b'!') | Some(b'#')) {
            pat = &pat[1..];
        }
        if pat.iter().all(u8::is_ascii_whitespace) {
            return None;
        }
        let mut absolute = false;
        let mut must_be_dir = false;
        if pat.first() == Some(&b'/') {
            absolute = true;
            pat = &pat[1..];
        }
        if pat.last() == Some(&b'/') {
            must_be_dir = true;
            pat = &pat[..pat.len() - 1];
        }
        Some(Self {
            text: pat.to_vec(),
            no_sub_dir: !pat.contains(&b'/'),
            absolute,
            must_be_dir,
        })
    }

    fn matches(&self, relative_path: &[u8]) -> bool {
        if self.must_be_dir {
            return false;
        }
        let target = if self.no_sub_dir && !self.absolute {
            match relative_path.iter().rposition(|&b| b == b'/') {
                Some(slash) => &relative_path[slash + 1..],
                None => relative_path,
            }
        } else {
            relative_path
        };
        wildmatch(&self.text, target)
    }
}

const WILDMATCH_DEPTH: usize = 64;

/// Match a gitattributes pattern (wildmatch with `WM_PATHNAME` semantics:
/// `*` and `?` do not cross `/`, `**` as a whole path component does).
fn wildmatch(pattern: &[u8], text: &[u8]) -> bool {
    match_recursive(pattern, text, 0)
}

fn match_recursive(pattern: &[u8], text: &[u8], depth: usize) -> bool {
    if depth >= WILDMATCH_DEPTH {
        return false;
    }
    let mut p = 0usize;
    let mut t = 0usize;
    while p < pattern.len() {
        match pattern[p] {
            b'\\' => {
                if p + 1 >= pattern.len() || t >= text.len() || text[t] != pattern[p + 1] {
                    return false;
                }
                p += 2;
                t += 1;
            }
            b'?' => {
                if t >= text.len() || text[t] == b'/' {
                    return false;
                }
                p += 1;
                t += 1;
            }
            b'*' => {
                let star_start = p;
                while p < pattern.len() && pattern[p] == b'*' {
                    p += 1;
                }
                let stars = p - star_start;
                if stars >= 2 {
                    let bounded_start = star_start == 0 || pattern[star_start - 1] == b'/';
                    let bounded_end = p == pattern.len()
                        || pattern[p] == b'/'
                        || (pattern[p] == b'\\' && pattern.get(p + 1) == Some(&b'/'));
                    if bounded_start && bounded_end {
                        if p == pattern.len() {
                            return true;
                        }
                        let after_slash = if pattern[p] == b'/' { p + 1 } else { p + 2 };
                        if match_recursive(&pattern[after_slash..], &text[t..], depth + 1) {
                            return true;
                        }
                        let mut index = t;
                        while index < text.len() {
                            if text[index] == b'/'
                                && match_recursive(
                                    &pattern[after_slash..],
                                    &text[index + 1..],
                                    depth + 1,
                                )
                            {
                                return true;
                            }
                            index += 1;
                        }
                        return false;
                    }
                }
                let rest = &pattern[p..];
                let mut index = t;
                loop {
                    if match_recursive(rest, &text[index..], depth + 1) {
                        return true;
                    }
                    if index >= text.len() || text[index] == b'/' {
                        return false;
                    }
                    index += 1;
                }
            }
            b'[' => {
                if t >= text.len() || text[t] == b'/' {
                    return false;
                }
                let (matched, next) = match_class(pattern, p, text[t]);
                if !matched {
                    return false;
                }
                p = next;
                t += 1;
            }
            literal => {
                if t >= text.len() || text[t] != literal {
                    return false;
                }
                p += 1;
                t += 1;
            }
        }
    }
    t == text.len()
}

fn match_class(pattern: &[u8], start: usize, ch: u8) -> (bool, usize) {
    let mut index = start + 1;
    if index >= pattern.len() {
        return (false, pattern.len());
    }
    let negate = pattern[index] == b'!' || pattern[index] == b'^';
    if negate {
        index += 1;
    }
    let content_start = index;
    if index < pattern.len() && pattern[index] == b']' {
        index += 1;
    }
    while index < pattern.len() && pattern[index] != b']' {
        index += 1;
    }
    if index >= pattern.len() {
        return (false, pattern.len());
    }
    let content = &pattern[content_start..index];
    let next = index + 1;

    let mut matched = false;
    let mut k = 0usize;
    while k < content.len() {
        let first = if content[k] == b'\\' && k + 1 < content.len() {
            k += 1;
            content[k]
        } else {
            content[k]
        };
        if k + 2 < content.len() && content[k + 1] == b'-' {
            let mut end = content[k + 2];
            if end == b'\\' && k + 3 < content.len() {
                end = content[k + 3];
                k += 1;
            }
            if first <= ch && ch <= end {
                matched = true;
            }
            k += 3;
        } else {
            if first == ch {
                matched = true;
            }
            k += 1;
        }
    }
    (matched != negate, next)
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum RawState {
    Set,
    Unset,
    Unspecified,
    Value(Vec<u8>),
}

#[derive(Clone, Debug)]
struct RawAssignment {
    name: String,
    state: RawState,
}

fn valid_attr_name(name: &[u8]) -> Option<String> {
    if name.is_empty() || name[0] == b'-' {
        return None;
    }
    if name
        .iter()
        .all(|b| matches!(b, b'-' | b'.' | b'_' | b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9'))
    {
        std::str::from_utf8(name).ok().map(str::to_owned)
    } else {
        None
    }
}

fn parse_assignments(bytes: &[u8]) -> Option<Vec<RawAssignment>> {
    let mut result = Vec::new();
    for token in bytes.split(|b| b.is_ascii_whitespace()) {
        if token.is_empty() {
            continue;
        }
        let (head, value) = match token.iter().position(|&b| b == b'=') {
            Some(eq) => (&token[..eq], Some(&token[eq + 1..])),
            None => (token, None),
        };
        let (name_bytes, state) = if let Some(rest) = head.strip_prefix(b"-") {
            (rest, RawState::Unset)
        } else if let Some(rest) = head.strip_prefix(b"!") {
            (rest, RawState::Unspecified)
        } else {
            (
                head,
                match value {
                    Some(v) => RawState::Value(v.to_vec()),
                    None => RawState::Set,
                },
            )
        };
        let name = valid_attr_name(name_bytes)?;
        result.push(RawAssignment { name, state });
    }
    Some(result)
}

fn unquote_pattern(line: &[u8]) -> Option<(Vec<u8>, usize)> {
    let mut out = Vec::with_capacity(line.len());
    let mut index = 1usize;
    while index < line.len() {
        let byte = line[index];
        index += 1;
        match byte {
            b'"' => return Some((out, index)),
            b'\\' => {
                if index >= line.len() {
                    return None;
                }
                let escaped = line[index];
                index += 1;
                match escaped {
                    b'a' => out.push(0x07),
                    b'b' => out.push(0x08),
                    b'f' => out.push(0x0c),
                    b'n' => out.push(b'\n'),
                    b'r' => out.push(b'\r'),
                    b't' => out.push(b'\t'),
                    b'v' => out.push(0x0b),
                    b'\\' => out.push(b'\\'),
                    b'"' => out.push(b'"'),
                    b'0'..=b'7' => {
                        let mut value = u32::from(escaped - b'0');
                        for _ in 0..2 {
                            if index < line.len() && (b'0'..=b'7').contains(&line[index]) {
                                value = value * 8 + u32::from(line[index] - b'0');
                                index += 1;
                            } else {
                                break;
                            }
                        }
                        out.push(value as u8);
                    }
                    other => out.push(other),
                }
            }
            other => out.push(other),
        }
    }
    None
}

fn state_to_text_attr(state: &RawState) -> TextAttr {
    match state {
        RawState::Set => TextAttr::Set,
        RawState::Unset => TextAttr::Unset,
        RawState::Unspecified => TextAttr::Unspecified,
        RawState::Value(value) => {
            if value.as_slice() == b"auto" {
                TextAttr::Auto
            } else {
                TextAttr::Set
            }
        }
    }
}

fn apply_assignments(
    assignments: &[RawAssignment],
    macros: &std::collections::HashMap<String, Vec<RawAssignment>>,
    depth: usize,
    resolved: &mut Option<TextAttr>,
) {
    if depth > 16 {
        return;
    }
    for assignment in assignments {
        if assignment.name == "text" {
            *resolved = Some(state_to_text_attr(&assignment.state));
        } else if let Some(expansion) = macros.get(&assignment.name) {
            apply_assignments(expansion, macros, depth + 1, resolved);
        }
    }
}

const BUF_SIZE: usize = 64 * 1024;

impl GitAttrs {
    /// Load `.gitattributes` from `root`. Returns `None` if no file exists or
    /// the file cannot be parsed.
    pub(crate) fn load(root: &AbsoluteSystemPath) -> Option<Self> {
        let gitattributes_path = root.join_component(".gitattributes");
        let bytes = match std::fs::read(gitattributes_path.as_std_path()) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return None,
            Err(err) => {
                warn!(
                    path = %gitattributes_path,
                    "failed to parse .gitattributes, CRLF normalization will be skipped: {err}"
                );
                return None;
            }
        };

        let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes);
        let mut macros: std::collections::HashMap<String, Vec<RawAssignment>> =
            std::collections::HashMap::new();
        macros.insert(
            "binary".to_string(),
            vec![
                RawAssignment {
                    name: "diff".into(),
                    state: RawState::Unset,
                },
                RawAssignment {
                    name: "merge".into(),
                    state: RawState::Unset,
                },
                RawAssignment {
                    name: "text".into(),
                    state: RawState::Unset,
                },
            ],
        );

        let mut raw_lines: Vec<(AttrPattern, Vec<RawAssignment>)> = Vec::new();
        for raw_line in bytes.split(|&b| b == b'\n') {
            let line = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
            let line = match line.iter().position(|b| !matches!(b, b' ' | b'\t' | b'\r')) {
                Some(pos) => &line[pos..],
                None => continue,
            };
            if line.is_empty() || line[0] == b'#' {
                continue;
            }

            let (pattern_part, attrs_part): (Vec<u8>, &[u8]) = if line[0] == b'"' {
                match unquote_pattern(line) {
                    Some((unquoted, consumed)) => (unquoted, &line[consumed..]),
                    None => continue,
                }
            } else {
                match line.iter().position(|b| matches!(b, b' ' | b'\t' | b'\r')) {
                    Some(pos) => (line[..pos].to_vec(), &line[pos..]),
                    None => (line.to_vec(), &[][..]),
                }
            };

            let assignments = match parse_assignments(attrs_part) {
                Some(assignments) => assignments,
                None => continue,
            };

            if let Some(macro_name) = pattern_part.strip_prefix(b"[attr]") {
                if let Some(name) = valid_attr_name(macro_name) {
                    macros.insert(name, assignments);
                }
                continue;
            }

            let Some(pattern) = AttrPattern::parse(&pattern_part) else {
                continue;
            };
            raw_lines.push((pattern, assignments));
        }

        let mut lines = Vec::new();
        for (pattern, assignments) in raw_lines {
            let mut resolved = None;
            apply_assignments(&assignments, &macros, 0, &mut resolved);
            if let Some(text) = resolved {
                lines.push(AttrLine { pattern, text });
            }
        }
        Some(Self { lines })
    }

    /// Create a reusable scratch value for repeated calls to
    /// [`resolve_text_attr_with`]. Callers in hot loops (e.g. rayon
    /// parallel iterators) should create one per thread and pass it into
    /// each call.
    pub(crate) fn new_outcome(&self) -> AttrOutcome {
        AttrOutcome
    }

    /// Resolve the `text` attribute using a caller-supplied scratch value.
    pub(crate) fn resolve_text_attr_with(
        &self,
        relative_path: &str,
        _outcome: &mut AttrOutcome,
    ) -> TextAttr {
        for line in self.lines.iter().rev() {
            if line.pattern.matches(relative_path.as_bytes()) {
                return line.text;
            }
        }
        TextAttr::Unspecified
    }

    /// Convenience method that allocates a scratch value per call. Prefer
    /// [`resolve_text_attr_with`] in hot paths.
    pub(crate) fn resolve_text_attr(&self, relative_path: &str) -> TextAttr {
        let mut outcome = self.new_outcome();
        self.resolve_text_attr_with(relative_path, &mut outcome)
    }
}

/// Resolve cached attrs or load them from disk on demand.
///
/// `storage` provides owned backing when `cached` is `None` — callers
/// declare `let mut storage = None;` and pass `&mut storage` here.
pub(crate) fn resolve_or_load<'a>(
    cached: Option<&'a GitAttrs>,
    root: &AbsoluteSystemPath,
    storage: &'a mut Option<GitAttrs>,
) -> Option<&'a GitAttrs> {
    match cached {
        Some(a) => Some(a),
        None => {
            *storage = GitAttrs::load(root);
            storage.as_ref()
        }
    }
}

/// Whether normalization should actually be applied given the text attribute
/// and the file's scan results. Centralizes the decision so the git-path and
/// manual hash paths cannot diverge.
fn should_normalize(attr: TextAttr, scan: &ScanResult) -> bool {
    match attr {
        TextAttr::Set => scan.crlf_count > 0,
        TextAttr::Auto => !scan.is_binary && scan.crlf_count > 0,
        TextAttr::Unset | TextAttr::Unspecified => false,
    }
}

struct ScanResult {
    /// Total raw byte count (including \r bytes from CRLF pairs).
    byte_count: u64,
    /// Number of \r\n pairs found.
    crlf_count: u64,
    /// Whether git's `text=auto` heuristic classifies the content as binary
    /// (only meaningful when `detect_binary` was true). See [`BinaryStats`].
    is_binary: bool,
}

/// Mirrors git's `gather_stats()` + `convert_is_binary()` (convert.c), which
/// decide whether `text=auto` content is eol-converted on checkin. Content is
/// binary if it has a lone CR (one not followed by LF), any NUL byte, or
/// more than one non-printable byte per 128 printable ones. All of these are
/// counted over the whole file: the 8KB `buffer_is_binary()` probe is what
/// git uses for diffs, not for checkin conversion.
#[derive(Default)]
struct BinaryStats {
    /// Byte counts indexed by [`BYTE_CLASS`]. Printable bytes are not counted
    /// directly (bumping one counter for nearly every byte serializes the
    /// scan loop); [`BinaryStats::is_binary`] derives them from the total.
    class_counts: [u64; 5],
    last_byte: Option<u8>,
}

const CLASS_PRINTABLE: u8 = 0;
const CLASS_NONPRINTABLE: u8 = 1;
const CLASS_NUL: u8 = 2;
const CLASS_CR: u8 = 3;
const CLASS_LF: u8 = 4;

/// git's per-byte classification: BS, HT, ESC and FF are printable; other
/// control bytes and DEL are not; bytes >= 0x80 are printable. CR and LF are
/// tracked separately (git never counts them as (non)printable).
const BYTE_CLASS: [u8; 256] = {
    let mut table = [CLASS_PRINTABLE; 256];
    let mut b = 0;
    while b < 0x20 {
        table[b] = CLASS_NONPRINTABLE;
        b += 1;
    }
    table[0x7f] = CLASS_NONPRINTABLE;
    table[0x08] = CLASS_PRINTABLE;
    table[b'\t' as usize] = CLASS_PRINTABLE;
    table[0x1b] = CLASS_PRINTABLE;
    table[0x0c] = CLASS_PRINTABLE;
    table[0] = CLASS_NUL;
    table[b'\r' as usize] = CLASS_CR;
    table[b'\n' as usize] = CLASS_LF;
    table
};

impl BinaryStats {
    fn has_nul(&self) -> bool {
        self.class_counts[CLASS_NUL as usize] > 0
    }

    /// `crlf_count` is the number of CR bytes immediately followed by LF;
    /// every other CR is a lone CR. Once a NUL is seen the scan stops
    /// classifying, so the other counts are only complete without one.
    fn is_binary(&self, byte_count: u64, crlf_count: u64) -> bool {
        if self.has_nul() {
            return true;
        }
        let cr = self.class_counts[CLASS_CR as usize];
        let mut nonprintable = self.class_counts[CLASS_NONPRINTABLE as usize];
        let printable = byte_count - cr - nonprintable - self.class_counts[CLASS_LF as usize];
        // git doesn't count a trailing ^Z (DOS end-of-file marker).
        if self.last_byte == Some(0x1a) {
            nonprintable -= 1;
        }
        cr > crlf_count || (printable >> 7) < nonprintable
    }
}

/// Scan a file to count CRLF pairs, total byte length, and optionally
/// classify it as binary the way git's `text=auto` does.
#[cfg(test)]
fn scan_file(reader: &mut impl Read, detect_binary: bool) -> std::io::Result<ScanResult> {
    scan_file_and_feed(reader, detect_binary, |_| {})
}

/// Same as [`scan_file`], but also feeds each raw chunk to `on_data`. This
/// lets callers fuse the scan pass with a hash computation so the common case
/// (no normalization needed) completes in a single read of the file.
fn scan_file_and_feed(
    reader: &mut impl Read,
    detect_binary: bool,
    mut on_data: impl FnMut(&[u8]),
) -> std::io::Result<ScanResult> {
    let mut byte_count: u64 = 0;
    let mut crlf_count: u64 = 0;
    let mut binary_stats = BinaryStats::default();
    let mut prev_was_cr = false;
    let mut buf = [0u8; BUF_SIZE];

    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }

        // A NUL settles the classification, so skip it for the rest of the
        // file (binary files usually have one early).
        if detect_binary && !binary_stats.has_nul() {
            for &b in &buf[..n] {
                if b == b'\n' && prev_was_cr {
                    crlf_count += 1;
                }
                prev_was_cr = b == b'\r';
                let class = BYTE_CLASS[b as usize];
                if class != CLASS_PRINTABLE {
                    binary_stats.class_counts[class as usize] += 1;
                }
            }
            binary_stats.last_byte = Some(buf[n - 1]);
        } else {
            for &b in &buf[..n] {
                if b == b'\n' && prev_was_cr {
                    crlf_count += 1;
                }
                prev_was_cr = b == b'\r';
            }
        }

        on_data(&buf[..n]);
        byte_count += n as u64;
    }

    Ok(ScanResult {
        byte_count,
        crlf_count,
        is_binary: detect_binary && binary_stats.is_binary(byte_count, crlf_count),
    })
}

/// Stream file contents through `update`, normalizing CRLF→LF.
///
/// The output buffer is allocated once and reused across chunks, bounding
/// memory at ~128KB per call (64KB read buffer + 64KB output buffer).
fn stream_normalized(reader: &mut impl Read, mut update: impl FnMut(&[u8])) -> std::io::Result<()> {
    let mut buf = [0u8; BUF_SIZE];
    let mut out = Vec::with_capacity(BUF_SIZE);
    let mut prev_was_cr = false;

    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }

        out.clear();
        for &b in &buf[..n] {
            if prev_was_cr && b != b'\n' {
                out.push(b'\r');
            }
            if b != b'\r' {
                out.push(b);
            }
            prev_was_cr = b == b'\r';
        }
        update(&out);
    }

    if prev_was_cr {
        update(b"\r");
    }

    Ok(())
}

/// Incrementally computes a git blob oid using the `sha1` crate, which
/// dispatches to hardware SHA extensions at runtime (SHA-NI on x86, the
/// crypto extensions on aarch64). Both [`hash_file_as_git_blob`] and
/// [`manual_hash_file_maybe_normalized`] delegate to
/// [`hash_file_normalized`], which drives this hasher.
struct BlobHasher(Sha1);

impl BlobHasher {
    fn new() -> Self {
        Self(Sha1::new())
    }

    fn write_blob_header(&mut self, blob_len: u64) {
        self.0.update(b"blob ");
        self.0.update(blob_len.to_string().as_bytes());
        self.0.update(*b"\0");
    }

    fn update(&mut self, data: &[u8]) {
        self.0.update(data);
    }

    fn finalize(self) -> Result<OidHash, std::io::Error> {
        let result = self.0.finalize();
        let mut hex_buf = [0u8; 40];
        hex::encode_to_slice(result, &mut hex_buf).map_err(std::io::Error::other)?;
        Ok(OidHash::from_hex_buf(hex_buf))
    }
}

/// Hash a byte slice as a git blob. Used to verify symlink entries, whose
/// blob content is the link target path (no filters ever apply).
pub(crate) fn hash_bytes_as_blob(bytes: &[u8]) -> Result<OidHash, std::io::Error> {
    let mut hasher = BlobHasher::new();
    hasher.write_blob_header(bytes.len() as u64);
    hasher.update(bytes);
    hasher.finalize()
}

fn validate_file_type(
    path: &AbsoluteSystemPath,
    metadata: &std::fs::Metadata,
) -> Result<(), std::io::Error> {
    // Reject exotic file types (sockets, FIFOs, device nodes). Directories
    // pass through to fail naturally with a descriptive IsADirectory error.
    if !metadata.is_file() && !metadata.is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("{path}: not a regular file"),
        ));
    }
    Ok(())
}

/// Hash a file as a git blob, applying CRLF→LF normalization when the
/// `text` attribute requires it.
///
/// For `TextAttr::Auto`, binary classification (see [`BinaryStats`]) is
/// performed during the fused scan+hash pass — no separate file open.
///
/// Single-pass for the common case (no normalization needed):
/// 1. Get file length from metadata
/// 2. Fused scan + speculative raw hash: write blob header, then scan for CRLFs
///    while simultaneously feeding raw bytes into the hasher
/// 3. If no normalization needed, return the raw hash (one read total)
///
/// Two-pass only when CRLF normalization is actually required:
/// 1. Fused scan + speculative raw hash (result discarded)
/// 2. Seek to start, write normalized blob header, stream with CRLF→LF
///
/// Facts about how a blob hash was produced, used by the repo-index
/// verification pass to decide whether a stat-stale entry is provably
/// identical to what `git diff HEAD` would see.
#[derive(Debug, Clone, Copy)]
pub(crate) struct HashOutcome {
    /// Whether CRLF→LF normalization was applied (the returned oid is over
    /// normalized content, not raw bytes).
    pub(crate) normalized: bool,
    /// Number of `\r\n` pairs in the raw content.
    pub(crate) crlf_count: u64,
}

/// Memory bounded at ~128KB per call.
fn hash_file_normalized(
    file: &mut std::fs::File,
    file_len: u64,
    attr: TextAttr,
) -> Result<(OidHash, HashOutcome), std::io::Error> {
    // Fused scan + speculative raw hash in a single pass. The blob header
    // uses the raw file length; if normalization turns out to be needed we
    // discard this hash and do a second pass with the normalized length.
    let mut raw_hasher = BlobHasher::new();
    raw_hasher.write_blob_header(file_len);
    // Binary classification only matters for `text=auto` (`should_normalize`)
    // and walks every byte, so skip it for other attributes.
    let scan = scan_file_and_feed(file, attr == TextAttr::Auto, |data| {
        raw_hasher.update(data);
    })?;

    if !should_normalize(attr, &scan) {
        let outcome = HashOutcome {
            normalized: false,
            crlf_count: scan.crlf_count,
        };
        return Ok((raw_hasher.finalize()?, outcome));
    }

    // CRLF normalization required — second pass with the normalized length.
    // Safety: the file may have changed between the scan pass and this
    // normalization pass (TOCTOU). The length check below detects this.
    file.seek(SeekFrom::Start(0))?;
    let normalized_len = scan.byte_count.saturating_sub(scan.crlf_count);

    let mut hasher = BlobHasher::new();
    hasher.write_blob_header(normalized_len);
    let mut bytes_hashed: u64 = 0;
    stream_normalized(file, |data| {
        bytes_hashed += data.len() as u64;
        hasher.update(data);
    })?;
    if bytes_hashed != normalized_len {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "CRLF normalization length mismatch: scan predicted {normalized_len}, stream \
                 produced {bytes_hashed}"
            ),
        ));
    }
    let outcome = HashOutcome {
        normalized: true,
        crlf_count: scan.crlf_count,
    };
    Ok((hasher.finalize()?, outcome))
}

pub(crate) fn is_env_local(path: &str) -> bool {
    path.rsplit('/').next() == Some(".env.local")
}

// Keep cache-specific normalization separate from Git verification:
// verification must compare the actual working-tree content with Git's blob
// IDs.
fn hash_file_for_cache(
    path: &AbsoluteSystemPath,
    file: &mut std::fs::File,
    file_len: u64,
    attr: TextAttr,
) -> Result<OidHash, std::io::Error> {
    // Bound allocation for unusually large files. Unsupported files retain their
    // ordinary hash, preferring a cache miss over ambiguous normalization.
    if path.as_std_path().file_name() == Some(std::ffi::OsStr::new(".env.local"))
        && file_len <= 1024 * 1024
    {
        let mut bytes = Vec::new();
        file.take(1024 * 1024 + 1).read_to_end(&mut bytes)?;
        if bytes.len() <= 1024 * 1024
            && let Some(normalized) = crate::env_local::normalize_oidc_token(&bytes)
        {
            let mut reader = std::io::Cursor::new(&normalized);
            let scan = scan_file_and_feed(&mut reader, attr == TextAttr::Auto, |_| {})?;
            let normalize_crlf = should_normalize(attr, &scan);
            // Domain separation prevents transformed hashes from reusing an
            // older cache entry that happened to contain the placeholder.
            const DOMAIN: &[u8] = b"turborepo:env-local-oidc:v1\0";
            let len = normalized.len() as u64 - if normalize_crlf { scan.crlf_count } else { 0 };
            let mut hasher = BlobHasher::new();
            hasher.write_blob_header(DOMAIN.len() as u64 + len);
            hasher.update(DOMAIN);
            if normalize_crlf {
                reader.set_position(0);
                stream_normalized(&mut reader, |data| hasher.update(data))?;
            } else {
                hasher.update(&normalized);
            }
            return hasher.finalize();
        }
        file.seek(SeekFrom::Start(0))?;
    }
    Ok(hash_file_normalized(file, file_len, attr)?.0)
}

/// Hash a working-tree file as a git blob (used when `.git/` is present).
///
/// Uses the `sha1` crate rather than collision-detected SHA-1
/// (`sha1_checked`, a Rust port of sha1dc). The `sha1` crate dispatches to
/// hardware SHA extensions at runtime (SHA-NI on x86, the crypto extensions
/// on aarch64), which is 5-8x faster than sha1dc's software compression.
/// Collision detection buys nothing here: these oids are derived from local
/// working-tree contents to serve as cache-key inputs, and an actor who can
/// place a crafted collision pair in the repo can already modify the build
/// itself. Outputs are bit-identical to git for all non-colliding inputs,
/// enforced by differential tests against `git hash-object` below.
pub(crate) fn hash_file_as_git_blob(
    root: &AbsoluteSystemPath,
    path: &AbsoluteSystemPath,
    attr: TextAttr,
) -> Result<Option<OidHash>, std::io::Error> {
    let is_link = std::fs::symlink_metadata(path)?.is_symlink();
    let link_blob = || {
        let target = std::fs::read_link(path)?;
        hash_bytes_as_blob(target.as_os_str().as_encoded_bytes()).map(Some)
    };
    // Avoid opening sockets, FIFOs, devices, and directories. Metadata from the
    // opened handle below remains authoritative if the path changes afterward.
    let metadata = std::fs::metadata(path)?;
    if is_link && metadata.is_dir() {
        return link_blob();
    }
    if !metadata.is_file() {
        return Ok(None);
    }

    let target = path.to_realpath().map_err(|error| match error {
        turbopath::PathError::IO { source: error, .. } => error,
        error => std::io::Error::other(error),
    })?;
    let real_root = root.to_realpath().map_err(std::io::Error::other)?;
    let authored = real_root
        .resolve(&turbopath::AnchoredSystemPathBuf::relative_path_between(
            root, path,
        ))
        .clean()
        .map_err(std::io::Error::other)?;
    if target != authored {
        let inside = real_root.anchor(&target).is_ok_and(|relative| {
            !relative
                .components()
                .any(|part| turbopath::is_git_metadata_component(part.as_str()))
        });
        if !inside {
            return if is_link { link_blob() } else { Ok(None) };
        }
    }
    let mut file = std::fs::File::open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Ok(None);
    }
    if turbopath::file_realpath(&file)? != target.as_std_path() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "input changed while opening",
        ));
    }
    Ok(Some(hash_file_for_cache(
        path,
        &mut file,
        metadata.len(),
        attr,
    )?))
}

/// Hash a working-tree file and report how the hash was produced. Used by the
/// repo-index verification pass.
pub(crate) fn hash_file_for_verification(
    path: &AbsoluteSystemPath,
    attr: TextAttr,
) -> Result<(OidHash, HashOutcome), std::io::Error> {
    let mut file = std::fs::File::open(path)?;
    let metadata = file.metadata()?;
    validate_file_type(path, &metadata)?;
    hash_file_normalized(&mut file, metadata.len(), attr)
}

/// Hash via the manual code path (used after `turbo prune` removes `.git/`).
pub(crate) fn manual_hash_file_maybe_normalized(
    path: &AbsoluteSystemPath,
    attr: TextAttr,
) -> Result<OidHash, crate::Error> {
    let mut file = path.open().map_err(|source| crate::Error::Io {
        operation: "manual_hash_file_maybe_normalized",
        source,
        backtrace: std::backtrace::Backtrace::capture(),
    })?;
    let metadata = file.metadata().map_err(|source| crate::Error::Io {
        operation: "manual_hash_file_maybe_normalized",
        source,
        backtrace: std::backtrace::Backtrace::capture(),
    })?;
    validate_file_type(path, &metadata).map_err(|source| crate::Error::Io {
        operation: "manual_hash_file_maybe_normalized",
        source,
        backtrace: std::backtrace::Backtrace::capture(),
    })?;
    hash_file_for_cache(path, &mut file, metadata.len(), attr).map_err(|source| crate::Error::Io {
        operation: "manual_hash_file_maybe_normalized",
        source,
        backtrace: std::backtrace::Backtrace::capture(),
    })
}

#[cfg(test)]
mod tests {
    use turbopath::AbsoluteSystemPathBuf;

    use super::*;

    fn hash_file_as_git_blob(
        path: &AbsoluteSystemPath,
        attr: TextAttr,
    ) -> Result<Option<OidHash>, std::io::Error> {
        super::hash_file_as_git_blob(path.parent().unwrap(), path, attr)
    }

    fn tmp_dir() -> (tempfile::TempDir, AbsoluteSystemPathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let dir = AbsoluteSystemPathBuf::try_from(tmp.path())
            .unwrap()
            .to_realpath()
            .unwrap();
        (tmp, dir)
    }

    #[test]
    fn test_oidc_cache_normalization_preserves_git_verification_and_file() {
        let (_tmp, root) = tmp_dir();
        let path = root.join_component(".env.local");
        for attr in [
            TextAttr::Unspecified,
            TextAttr::Set,
            TextAttr::Auto,
            TextAttr::Unset,
        ] {
            let initial = b"VERCEL_OIDC_TOKEN=first\r\nOTHER=keep\r\n";
            std::fs::write(&path, initial).unwrap();
            let cache_hash = hash_file_as_git_blob(&path, attr).unwrap().unwrap();
            assert_eq!(
                cache_hash,
                manual_hash_file_maybe_normalized(&path, attr).unwrap()
            );
            let raw_hash = hash_file_for_verification(&path, attr).unwrap().0;
            assert_ne!(cache_hash, raw_hash);
            assert_eq!(std::fs::read(&path).unwrap(), initial);

            std::fs::write(&path, b"VERCEL_OIDC_TOKEN=a-longer-token\r\nOTHER=keep\r\n").unwrap();
            assert_eq!(
                cache_hash,
                hash_file_as_git_blob(&path, attr).unwrap().unwrap()
            );
            assert_ne!(raw_hash, hash_file_for_verification(&path, attr).unwrap().0);
            std::fs::write(&path, b"OTHER=keep\r\n").unwrap();
            assert_ne!(
                cache_hash,
                hash_file_as_git_blob(&path, attr).unwrap().unwrap()
            );
        }
    }

    #[test]
    fn test_oidc_cache_normalization_obeys_crlf_attributes() {
        let (_tmp, root) = tmp_dir();
        let path = root.join_component(".env.local");
        for attr in [
            TextAttr::Unspecified,
            TextAttr::Set,
            TextAttr::Auto,
            TextAttr::Unset,
        ] {
            std::fs::write(&path, b"VERCEL_OIDC_TOKEN=first\r\nOTHER=keep\r\n").unwrap();
            let crlf = hash_file_as_git_blob(&path, attr).unwrap().unwrap();
            std::fs::write(&path, b"VERCEL_OIDC_TOKEN=second\nOTHER=keep\n").unwrap();
            let lf = hash_file_as_git_blob(&path, attr).unwrap().unwrap();
            assert_eq!(crlf == lf, matches!(attr, TextAttr::Set | TextAttr::Auto));
        }
    }

    #[test]
    fn test_oidc_cache_normalization_fallback_and_domain_separation() {
        let (_tmp, root) = tmp_dir();
        let path = root.join_component(".env.local");
        for bytes in [
            b"OTHER=keep\n".as_slice(),
            b"VERCEL_OIDC_TOKEN=one\nVERCEL_OIDC_TOKEN=two\n",
            b"OTHER=\"unterminated\nVERCEL_OIDC_TOKEN=one\n",
        ] {
            std::fs::write(&path, bytes).unwrap();
            assert_eq!(
                hash_file_as_git_blob(&path, TextAttr::Unspecified)
                    .unwrap()
                    .unwrap(),
                hash_bytes_as_blob(bytes).unwrap()
            );
        }
        let bytes = b"VERCEL_OIDC_TOKEN=__TURBOREPO_VERCEL_OIDC_TOKEN__\n";
        std::fs::write(&path, bytes).unwrap();
        assert_ne!(
            hash_file_as_git_blob(&path, TextAttr::Unspecified)
                .unwrap()
                .unwrap(),
            hash_bytes_as_blob(bytes).unwrap()
        );

        let mut oversized = b"VERCEL_OIDC_TOKEN=one\n#".to_vec();
        oversized.resize(1024 * 1024 + 1, b'x');
        std::fs::write(&path, &oversized).unwrap();
        assert_eq!(
            hash_file_as_git_blob(&path, TextAttr::Unspecified)
                .unwrap()
                .unwrap(),
            hash_bytes_as_blob(&oversized).unwrap()
        );
    }

    // -- scan_file tests --

    #[test]
    fn test_scan_empty_file() {
        let (_tmp, root) = tmp_dir();
        let path = root.join_component("empty.txt");
        std::fs::write(path.as_std_path(), b"").unwrap();
        let mut f = std::fs::File::open(path.as_std_path()).unwrap();
        let scan = scan_file(&mut f, false).unwrap();
        assert_eq!(scan.byte_count, 0);
        assert_eq!(scan.crlf_count, 0);
        assert!(!scan.is_binary);
    }

    #[test]
    fn test_scan_pure_crlf() {
        let (_tmp, root) = tmp_dir();
        let path = root.join_component("crlf.txt");
        std::fs::write(path.as_std_path(), b"a\r\nb\r\nc\r\n").unwrap();
        let mut f = std::fs::File::open(path.as_std_path()).unwrap();
        let scan = scan_file(&mut f, false).unwrap();
        assert_eq!(scan.byte_count, 9);
        assert_eq!(scan.crlf_count, 3);
    }

    #[test]
    fn test_scan_binary_with_crlf() {
        let (_tmp, root) = tmp_dir();
        let path = root.join_component("binary.bin");
        std::fs::write(path.as_std_path(), [0x00, b'\r', b'\n', 0xFF]).unwrap();
        let mut f = std::fs::File::open(path.as_std_path()).unwrap();
        let scan = scan_file(&mut f, true).unwrap();
        assert_eq!(scan.byte_count, 4);
        assert_eq!(scan.crlf_count, 1);
        assert!(scan.is_binary);
    }

    #[test]
    fn test_scan_lone_cr() {
        let (_tmp, root) = tmp_dir();
        let path = root.join_component("lone-cr.txt");
        std::fs::write(path.as_std_path(), b"hello\rworld\n").unwrap();
        let mut f = std::fs::File::open(path.as_std_path()).unwrap();
        let scan = scan_file(&mut f, false).unwrap();
        assert_eq!(scan.crlf_count, 0);
    }

    #[test]
    fn test_scan_old_mac_cr_only() {
        let (_tmp, root) = tmp_dir();
        let path = root.join_component("old-mac.txt");
        std::fs::write(path.as_std_path(), b"hello\rworld\r").unwrap();
        let mut f = std::fs::File::open(path.as_std_path()).unwrap();
        let scan = scan_file(&mut f, false).unwrap();
        assert_eq!(scan.crlf_count, 0);
        assert_eq!(scan.byte_count, 12);
    }

    #[test]
    fn test_scan_binary_detect_nul_after_first_chunk() {
        let (_tmp, root) = tmp_dir();
        let path = root.join_component("late-nul.bin");
        // git classifies the whole file for checkin conversion (the 8KB probe
        // is only used for diffs), so a NUL in a later read chunk counts.
        let mut content = vec![b'x'; BUF_SIZE + 10];
        content.push(0x00);
        std::fs::write(path.as_std_path(), &content).unwrap();
        let mut f = std::fs::File::open(path.as_std_path()).unwrap();
        let scan = scan_file(&mut f, true).unwrap();
        assert!(
            scan.is_binary,
            "NUL anywhere in the file must classify it as binary"
        );
    }

    #[test]
    fn test_scan_binary_detect_nul_in_first_8kb() {
        let (_tmp, root) = tmp_dir();
        let path = root.join_component("early-nul.bin");
        let mut content = vec![b'x'; 100];
        content.push(0x00);
        content.extend_from_slice(&[b'y'; 100]);
        std::fs::write(path.as_std_path(), &content).unwrap();
        let mut f = std::fs::File::open(path.as_std_path()).unwrap();
        let scan = scan_file(&mut f, true).unwrap();
        assert!(scan.is_binary);
    }

    #[test]
    fn test_scan_crlf_split_across_chunk_boundary() {
        let (_tmp, root) = tmp_dir();
        let path = root.join_component("boundary.txt");
        // \r is the last byte of the first 64KB chunk, \n is the first
        // byte of the second chunk
        let mut content = vec![b'x'; BUF_SIZE - 1];
        content.push(b'\r');
        content.push(b'\n');
        content.extend_from_slice(b"after");
        std::fs::write(path.as_std_path(), &content).unwrap();

        let mut f = std::fs::File::open(path.as_std_path()).unwrap();
        let scan = scan_file(&mut f, false).unwrap();
        assert_eq!(
            scan.crlf_count, 1,
            "CRLF split across chunk boundary must be detected"
        );
        assert_eq!(scan.byte_count, (BUF_SIZE + 6) as u64);
    }

    #[test]
    fn test_scan_standalone_cr_at_chunk_boundary() {
        let (_tmp, root) = tmp_dir();
        let path = root.join_component("boundary-cr.txt");
        // \r is the last byte of the first chunk, next byte is NOT \n
        let mut content = vec![b'x'; BUF_SIZE - 1];
        content.push(b'\r');
        content.push(b'y'); // not \n
        std::fs::write(path.as_std_path(), &content).unwrap();

        let mut f = std::fs::File::open(path.as_std_path()).unwrap();
        let scan = scan_file(&mut f, false).unwrap();
        assert_eq!(
            scan.crlf_count, 0,
            "standalone \\r at chunk boundary must not be counted as CRLF"
        );
    }

    // -- stream_normalized tests --

    #[test]
    fn test_stream_normalized_basic() {
        let input = b"a\r\nb\r\nc\r\n";
        let mut output = Vec::new();
        stream_normalized(&mut &input[..], |data| output.extend_from_slice(data)).unwrap();
        assert_eq!(output, b"a\nb\nc\n");
    }

    #[test]
    fn test_stream_normalized_preserves_standalone_cr() {
        let input = b"hello\rworld\n";
        let mut output = Vec::new();
        stream_normalized(&mut &input[..], |data| output.extend_from_slice(data)).unwrap();
        assert_eq!(output, b"hello\rworld\n");
    }

    #[test]
    fn test_stream_normalized_trailing_cr() {
        let input = b"data\r";
        let mut output = Vec::new();
        stream_normalized(&mut &input[..], |data| output.extend_from_slice(data)).unwrap();
        assert_eq!(output, b"data\r");
    }

    #[test]
    fn test_stream_normalized_chunk_boundary_crlf() {
        // \r at end of first chunk, \n at start of second
        let mut input = vec![b'x'; BUF_SIZE - 1];
        input.push(b'\r');
        input.push(b'\n');
        input.extend_from_slice(b"end");

        let mut output = Vec::new();
        stream_normalized(&mut &input[..], |data| output.extend_from_slice(data)).unwrap();

        let mut expected = vec![b'x'; BUF_SIZE - 1];
        expected.push(b'\n');
        expected.extend_from_slice(b"end");
        assert_eq!(
            output, expected,
            "CRLF split across chunk boundary must be normalized"
        );
    }

    #[test]
    fn test_stream_normalized_chunk_boundary_standalone_cr() {
        // \r at end of first chunk, NOT followed by \n
        let mut input = vec![b'x'; BUF_SIZE - 1];
        input.push(b'\r');
        input.push(b'y');

        let mut output = Vec::new();
        stream_normalized(&mut &input[..], |data| output.extend_from_slice(data)).unwrap();

        let mut expected = vec![b'x'; BUF_SIZE - 1];
        expected.push(b'\r');
        expected.push(b'y');
        assert_eq!(
            output, expected,
            "standalone \\r at chunk boundary must be preserved"
        );
    }

    // -- hash function tests --

    /// Verify that our normalized hashing produces OIDs identical to
    /// `git hash-object --path` (which applies .gitattributes filters).
    /// This is the ground-truth test for CRLF normalization correctness.
    #[test]
    fn test_normalized_hash_matches_git_hash_object_with_filters() {
        let (_tmp, root) = tmp_dir();

        std::process::Command::new("git")
            .args(["init"])
            .current_dir(root.as_std_path())
            .output()
            .unwrap();
        std::process::Command::new("git")
            .args(["config", "--local", "core.autocrlf", "false"])
            .current_dir(root.as_std_path())
            .output()
            .unwrap();
        std::fs::write(root.as_std_path().join(".gitattributes"), "* text=auto\n").unwrap();

        let cases: Vec<(&str, Vec<u8>)> = vec![
            ("pure-crlf.txt", b"a\r\nb\r\nc\r\n".to_vec()),
            ("mixed.txt", b"line1\nline2\r\nline3\n".to_vec()),
            ("no-crlf.txt", b"just lf\n".to_vec()),
            ("empty.txt", b"".to_vec()),
        ];

        for (name, content) in &cases {
            std::fs::write(root.as_std_path().join(name), content).unwrap();
        }

        for (name, _) in &cases {
            let output = std::process::Command::new("git")
                .args(["hash-object", "--path", name, "--stdin"])
                .stdin(std::process::Stdio::from(
                    std::fs::File::open(root.as_std_path().join(name)).unwrap(),
                ))
                .current_dir(root.as_std_path())
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "git hash-object --path failed for {name}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            let expected = String::from_utf8(output.stdout).unwrap();
            let expected = expected.trim();

            let path = root.join_component(name);
            let actual = hash_file_as_git_blob(&path, TextAttr::Auto)
                .unwrap()
                .unwrap();

            assert_eq!(
                &*actual, expected,
                "normalized hash for {name} must match git hash-object --path (with filters)"
            );
        }
    }

    /// Edge-case content shapes (trailing/standalone CR, chunk-boundary
    /// CRLF under `text`, binary auto-detection) verified against
    /// `git hash-object --path`, the ground truth for blob oids.
    #[test]
    fn test_edge_case_hashes_match_git_hash_object() {
        let (_tmp, root) = tmp_dir();

        std::process::Command::new("git")
            .args(["init"])
            .current_dir(root.as_std_path())
            .output()
            .unwrap();
        std::process::Command::new("git")
            .args(["config", "--local", "core.autocrlf", "false"])
            .current_dir(root.as_std_path())
            .output()
            .unwrap();
        // Extension-based attrs let one repo cover both `text` and
        // `text=auto` while `git hash-object --path` derives the same
        // attribute we pass to our hasher.
        std::fs::write(
            root.as_std_path().join(".gitattributes"),
            "*.set text\n*.auto text=auto\n",
        )
        .unwrap();

        let mut boundary_content = vec![b'x'; BUF_SIZE - 1];
        boundary_content.push(b'\r');
        boundary_content.push(b'\n');
        boundary_content.extend_from_slice(b"after-boundary");

        let cases: Vec<(&str, Vec<u8>, TextAttr)> = vec![
            ("empty.set", vec![], TextAttr::Set),
            ("lf-only.set", b"line1\nline2\n".to_vec(), TextAttr::Set),
            ("trailing-cr.set", b"data\r".to_vec(), TextAttr::Set),
            (
                "standalone-cr.set",
                b"hello\rworld\n".to_vec(),
                TextAttr::Set,
            ),
            ("boundary-crlf.set", boundary_content, TextAttr::Set),
            (
                "auto-text.auto",
                b"hello\r\nworld\r\n".to_vec(),
                TextAttr::Auto,
            ),
            // Auto with binary content (NUL byte) — hashed raw
            (
                "auto-binary.auto",
                vec![0x00, b'\r', b'\n', 0xFF],
                TextAttr::Auto,
            ),
        ];

        for (name, content, attr) in &cases {
            let path = root.join_component(name);
            std::fs::write(path.as_std_path(), content).unwrap();

            let output = std::process::Command::new("git")
                .args(["hash-object", "--path", name, "--stdin"])
                .stdin(std::process::Stdio::from(
                    std::fs::File::open(path.as_std_path()).unwrap(),
                ))
                .current_dir(root.as_std_path())
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "git hash-object --path failed for {name}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            let expected = String::from_utf8(output.stdout).unwrap();
            let expected = expected.trim();

            let fast_result = hash_file_as_git_blob(&path, *attr).unwrap().unwrap();
            let manual_result = manual_hash_file_maybe_normalized(&path, *attr).unwrap();

            assert_eq!(
                &*fast_result, expected,
                "hash must match git hash-object --path for {name} (attr={attr:?})"
            );
            assert_eq!(
                fast_result, manual_result,
                "git-path and manual-path hashing must agree for {name} (attr={attr:?})"
            );
        }
    }

    /// `text=auto` only converts content git's `convert_is_binary()` treats
    /// as text: no lone CR, no NUL anywhere, and at most one non-printable
    /// byte per 128 printable ones (a trailing ^Z excepted). Verified against
    /// `git hash-object --path`, including read-chunk boundaries.
    #[test]
    fn test_text_auto_binary_classification_matches_git() {
        let (_tmp, root) = tmp_dir();

        std::process::Command::new("git")
            .args(["init"])
            .current_dir(root.as_std_path())
            .output()
            .unwrap();
        std::process::Command::new("git")
            .args(["config", "--local", "core.autocrlf", "false"])
            .current_dir(root.as_std_path())
            .output()
            .unwrap();
        std::fs::write(root.as_std_path().join(".gitattributes"), "* text=auto\n").unwrap();

        let with_ratio = |printable: usize| {
            let mut v = vec![b'p'; printable];
            v.push(0x01);
            v.extend_from_slice(b"\r\n");
            v
        };
        let around_boundary = |cr_follower: &[u8]| {
            let mut v = vec![b'x'; BUF_SIZE - 1];
            v.push(b'\r');
            v.extend_from_slice(cr_follower);
            v.extend_from_slice(b"tail\r\n");
            v
        };
        let mut nul_after_chunk = b"a\r\n".to_vec();
        nul_after_chunk.extend(vec![b'x'; BUF_SIZE + 100]);
        nul_after_chunk.extend_from_slice(b"\x00\r\n");
        let mut nul_after_8kb = b"a\r\n".to_vec();
        nul_after_8kb.extend(vec![b'x'; 9000]);
        nul_after_8kb.extend_from_slice(b"\x00\r\n");

        let cases: Vec<(&str, Vec<u8>)> = vec![
            ("crlf", b"a\r\nb\r\n".to_vec()),
            ("lone-cr", b"a\r\nb\rc\r\n".to_vec()),
            ("trailing-cr", b"a\r\nb\r".to_vec()),
            ("cr-cr-lf", b"a\r\r\nb\r\n".to_vec()),
            ("nul-after-8kb", nul_after_8kb),
            ("nul-after-chunk", nul_after_chunk),
            ("control", b"a\x01\r\nb\r\n".to_vec()),
            ("del", b"\x7f\x7f\r\nb\r\n".to_vec()),
            ("printable-controls", b"\x08\t\x1b\x0c\r\n".to_vec()),
            ("ratio-text", with_ratio(128)),
            ("ratio-binary", with_ratio(127)),
            ("trailing-ctrl-z", b"a\r\nb\r\n\x1a".to_vec()),
            ("inner-ctrl-z", b"a\x1a\r\nb\r\n".to_vec()),
            ("high-bytes", b"\xef\xbb\xbfa\r\nb\r\n".to_vec()),
            ("boundary-crlf", around_boundary(b"\n")),
            ("boundary-lone-cr", around_boundary(b"y")),
        ];

        for (name, content) in &cases {
            let path = root.join_component(name);
            std::fs::write(path.as_std_path(), content).unwrap();

            let output = std::process::Command::new("git")
                .args(["hash-object", "--path", name, "--stdin"])
                .stdin(std::process::Stdio::from(
                    std::fs::File::open(path.as_std_path()).unwrap(),
                ))
                .current_dir(root.as_std_path())
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "git hash-object --path failed for {name}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            let expected = String::from_utf8(output.stdout).unwrap();
            let expected = expected.trim();

            let cache_hash = hash_file_as_git_blob(&path, TextAttr::Auto)
                .unwrap()
                .unwrap();
            let manual_hash = manual_hash_file_maybe_normalized(&path, TextAttr::Auto).unwrap();
            let (verify_hash, _) = hash_file_for_verification(&path, TextAttr::Auto).unwrap();
            assert_eq!(&*cache_hash, expected, "cache hash for {name}");
            assert_eq!(&*manual_hash, expected, "manual hash for {name}");
            assert_eq!(&*verify_hash, expected, "verification hash for {name}");
        }
    }

    // -- GitAttrs tests --

    #[test]
    fn test_gitattrs_load_and_resolve() {
        let (_tmp, root) = tmp_dir();
        std::fs::write(
            root.as_std_path().join(".gitattributes"),
            "* text=auto\n*.png binary\n*.md text\n*.dat -text\n",
        )
        .unwrap();

        let attrs = GitAttrs::load(&root).expect("should load .gitattributes");

        assert_eq!(attrs.resolve_text_attr("README.md"), TextAttr::Set);
        assert_eq!(attrs.resolve_text_attr("src/index.ts"), TextAttr::Auto);
        assert_eq!(attrs.resolve_text_attr("image.png"), TextAttr::Unset);
        assert_eq!(attrs.resolve_text_attr("data.dat"), TextAttr::Unset);
    }

    #[test]
    fn test_gitattrs_returns_none_when_missing() {
        let (_tmp, root) = tmp_dir();
        assert!(GitAttrs::load(&root).is_none());
    }

    // -- hash_file_as_git_blob edge-case tests --

    #[test]
    fn test_hash_binary_file_with_auto_is_raw() {
        let (_tmp, root) = tmp_dir();
        let path = root.join_component("binary.bin");
        let content = vec![0x00, b'\r', b'\n', 0xFF, 0xFE];
        std::fs::write(path.as_std_path(), &content).unwrap();

        // With Auto, binary should be hashed raw (no normalization)
        let auto_result = hash_file_as_git_blob(&path, TextAttr::Auto)
            .unwrap()
            .unwrap();

        // With Unspecified, should also be raw
        let raw_result = hash_file_as_git_blob(&path, TextAttr::Unspecified)
            .unwrap()
            .unwrap();

        // Both should produce the same hash (raw bytes)
        assert_eq!(
            auto_result, raw_result,
            "binary file with Auto should hash the same as Unspecified (raw)"
        );
    }

    #[test]
    fn test_hash_text_auto_normalizes_crlf() {
        let (_tmp, root) = tmp_dir();
        let path = root.join_component("text.txt");
        std::fs::write(path.as_std_path(), b"a\r\nb\r\n").unwrap();

        let auto_hash = hash_file_as_git_blob(&path, TextAttr::Auto)
            .unwrap()
            .unwrap();
        let set_hash = hash_file_as_git_blob(&path, TextAttr::Set)
            .unwrap()
            .unwrap();

        // Both Auto and Set should normalize CRLF for a text file
        assert_eq!(auto_hash, set_hash);

        // Unspecified should hash raw (different from normalized)
        let raw_hash = hash_file_as_git_blob(&path, TextAttr::Unspecified)
            .unwrap()
            .unwrap();
        assert_ne!(
            auto_hash, raw_hash,
            "normalized hash should differ from raw for CRLF content"
        );
    }

    /// Verify chunk-boundary CRLF normalization against `git hash-object`.
    #[test]
    fn test_chunk_boundary_crlf_matches_git() {
        let (_tmp, root) = tmp_dir();

        std::process::Command::new("git")
            .args(["init"])
            .current_dir(root.as_std_path())
            .output()
            .unwrap();
        std::process::Command::new("git")
            .args(["config", "--local", "core.autocrlf", "false"])
            .current_dir(root.as_std_path())
            .output()
            .unwrap();
        std::fs::write(root.as_std_path().join(".gitattributes"), "* text=auto\n").unwrap();

        // \r at end of first 64KB chunk, \n at start of second
        let mut content = vec![b'A'; BUF_SIZE - 1];
        content.push(b'\r');
        content.push(b'\n');
        content.extend_from_slice(b"tail");

        let name = "boundary.txt";
        std::fs::write(root.as_std_path().join(name), &content).unwrap();

        let output = std::process::Command::new("git")
            .args(["hash-object", "--path", name, "--stdin"])
            .stdin(std::process::Stdio::from(
                std::fs::File::open(root.as_std_path().join(name)).unwrap(),
            ))
            .current_dir(root.as_std_path())
            .output()
            .unwrap();
        assert!(output.status.success());
        let expected = String::from_utf8(output.stdout).unwrap();
        let expected = expected.trim();

        let path = root.join_component(name);
        let actual = hash_file_as_git_blob(&path, TextAttr::Auto)
            .unwrap()
            .unwrap();

        assert_eq!(
            &*actual, expected,
            "chunk-boundary CRLF normalization must match git hash-object"
        );
    }
}
