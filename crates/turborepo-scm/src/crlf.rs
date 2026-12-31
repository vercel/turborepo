use std::io::{Read, Seek, SeekFrom};

use gix_attributes::{Search, search::MetadataCollection};
use sha1::{Digest, Sha1};
use tracing::warn;
use turbopath::AbsoluteSystemPath;

use crate::OidHash;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TextAttr {
    Set,
    Auto,
    Unset,
    Unspecified,
}

pub(crate) struct GitAttrs {
    search: Search,
    collection: MetadataCollection,
}

const BUF_SIZE: usize = 64 * 1024;

impl GitAttrs {
    pub(crate) fn load(root: &AbsoluteSystemPath) -> Option<Self> {
        let mut buf = Vec::new();
        let mut collection = MetadataCollection::default();

        let mut search = match Search::new_globals(
            std::iter::empty::<std::path::PathBuf>(),
            &mut buf,
            &mut collection,
        ) {
            Ok(s) => s,
            Err(e) => {
                warn!("failed to initialize gitattributes globals: {e}");
                Search::default()
            }
        };

        let gitattributes_path = root.join_component(".gitattributes");
        let added = match search.add_patterns_file(
            gitattributes_path.as_std_path().into(),
            false,
            Some(root.as_std_path()),
            &mut buf,
            &mut collection,
            true,
        ) {
            Ok(added) => added,
            Err(e) => {
                warn!(
                    path = %gitattributes_path,
                    "failed to parse .gitattributes, CRLF normalization will be skipped: {e}"
                );
                false
            }
        };

        if !added {
            return None;
        }

        Some(Self { search, collection })
    }

    pub(crate) fn new_outcome(&self) -> gix_attributes::search::Outcome {
        let mut outcome = gix_attributes::search::Outcome::default();
        outcome.initialize(&self.collection);
        outcome
    }

    pub(crate) fn resolve_text_attr_with(
        &self,
        relative_path: &str,
        outcome: &mut gix_attributes::search::Outcome,
    ) -> TextAttr {
        outcome.reset();

        let matched = self.search.pattern_matching_relative_path(
            relative_path.into(),
            gix_attributes::glob::pattern::Case::Sensitive,
            Some(false),
            outcome,
        );

        if !matched {
            return TextAttr::Unspecified;
        }

        Self::text_attr_from_outcome(outcome)
    }

    pub(crate) fn resolve_text_attr(&self, relative_path: &str) -> TextAttr {
        let mut outcome = self.new_outcome();
        self.resolve_text_attr_with(relative_path, &mut outcome)
    }

    fn text_attr_from_outcome(outcome: &gix_attributes::search::Outcome) -> TextAttr {
        for m in outcome.iter() {
            if m.assignment.name.as_str() == "text" {
                return match m.assignment.state {
                    gix_attributes::StateRef::Set => TextAttr::Set,
                    gix_attributes::StateRef::Unset => TextAttr::Unset,
                    gix_attributes::StateRef::Value(v) => {
                        if v.as_bstr() == "auto" {
                            TextAttr::Auto
                        } else {
                            TextAttr::Set
                        }
                    }
                    gix_attributes::StateRef::Unspecified => TextAttr::Unspecified,
                };
            }
        }

        TextAttr::Unspecified
    }
}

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

fn should_normalize(attr: TextAttr, scan: &ScanResult) -> bool {
    match attr {
        TextAttr::Set => scan.crlf_count > 0,
        TextAttr::Auto => !scan.is_binary && scan.crlf_count > 0,
        TextAttr::Unset | TextAttr::Unspecified => false,
    }
}

struct ScanResult {
    byte_count: u64,
    crlf_count: u64,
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

#[cfg(test)]
fn scan_file(reader: &mut impl Read, detect_binary: bool) -> std::io::Result<ScanResult> {
    scan_file_and_feed(reader, detect_binary, |_| {})
}

thread_local! {
    /// Per-thread reusable 64 KiB heap buffer for file hashing reads.
    /// Kept off the stack so worker frames stay small, and reused across files
    /// to avoid allocating and zeroing 64 KiB per file.
    static READ_BUF: std::cell::Cell<Vec<u8>> = const { std::cell::Cell::new(Vec::new()) };
    /// Per-thread reusable output buffer for CRLF normalization.
    static NORM_OUT_BUF: std::cell::Cell<Vec<u8>> = const { std::cell::Cell::new(Vec::new()) };
}

struct ReadBuffer(Vec<u8>);

impl ReadBuffer {
    fn acquire() -> Self {
        let mut buf = READ_BUF.with(std::cell::Cell::take);
        if buf.len() != BUF_SIZE {
            buf.resize(BUF_SIZE, 0);
        }
        Self(buf)
    }
}

impl std::ops::Deref for ReadBuffer {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        &self.0
    }
}

impl std::ops::DerefMut for ReadBuffer {
    fn deref_mut(&mut self) -> &mut [u8] {
        &mut self.0
    }
}

impl Drop for ReadBuffer {
    fn drop(&mut self) {
        let buf = std::mem::take(&mut self.0);
        if buf.len() == BUF_SIZE {
            let _ = READ_BUF.try_with(|cell| cell.set(buf));
        }
    }
}

struct NormOutBuffer(Vec<u8>);

impl NormOutBuffer {
    fn acquire() -> Self {
        let mut buf = NORM_OUT_BUF.with(std::cell::Cell::take);
        buf.clear();
        if buf.capacity() < BUF_SIZE {
            buf.reserve(BUF_SIZE - buf.capacity());
        }
        Self(buf)
    }
}

impl std::ops::Deref for NormOutBuffer {
    type Target = Vec<u8>;

    fn deref(&self) -> &Vec<u8> {
        &self.0
    }
}

impl std::ops::DerefMut for NormOutBuffer {
    fn deref_mut(&mut self) -> &mut Vec<u8> {
        &mut self.0
    }
}

impl Drop for NormOutBuffer {
    fn drop(&mut self) {
        let mut buf = std::mem::take(&mut self.0);
        buf.clear();
        if buf.capacity() <= BUF_SIZE * 2 {
            let _ = NORM_OUT_BUF.try_with(|cell| cell.set(buf));
        }
    }
}

fn scan_file_and_feed(
    reader: &mut impl Read,
    detect_binary: bool,
    mut on_data: impl FnMut(&[u8]),
) -> std::io::Result<ScanResult> {
    let mut byte_count: u64 = 0;
    let mut crlf_count: u64 = 0;
    let mut binary_stats = BinaryStats::default();
    let mut prev_was_cr = false;
    let mut buf = ReadBuffer::acquire();

    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }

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

fn stream_normalized(reader: &mut impl Read, mut update: impl FnMut(&[u8])) -> std::io::Result<()> {
    let mut buf = ReadBuffer::acquire();
    let mut out = NormOutBuffer::acquire();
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
    if !metadata.is_file() && !metadata.is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("{path}: not a regular file"),
        ));
    }
    Ok(())
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct HashOutcome {
    pub(crate) normalized: bool,
    pub(crate) crlf_count: u64,
}

fn hash_file_normalized(
    file: &mut std::fs::File,
    file_len: u64,
    attr: TextAttr,
) -> Result<(OidHash, HashOutcome), std::io::Error> {
    let mut raw_hasher = BlobHasher::new();
    raw_hasher.write_blob_header(file_len);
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

fn hash_file_for_cache(
    path: &AbsoluteSystemPath,
    file: &mut std::fs::File,
    file_len: u64,
    attr: TextAttr,
) -> Result<OidHash, std::io::Error> {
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

pub(crate) fn hash_file_for_verification(
    path: &AbsoluteSystemPath,
    attr: TextAttr,
) -> Result<(OidHash, HashOutcome), std::io::Error> {
    let mut file = std::fs::File::open(path)?;
    let metadata = file.metadata()?;
    validate_file_type(path, &metadata)?;
    hash_file_normalized(&mut file, metadata.len(), attr)
}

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

    /// Bytes of stack between this frame and the callback that `read` runs.
    #[inline(never)]
    fn stack_depth_at_callback(read: impl FnOnce(&mut dyn FnMut())) -> usize {
        let outer = 0u8;
        let outer = std::hint::black_box(&raw const outer).addr();
        let mut depth = 0;
        read(&mut || {
            let inner = 0u8;
            let inner = std::hint::black_box(&raw const inner).addr();
            depth = depth.max(outer.abs_diff(inner));
        });
        depth
    }

    #[test]
    fn test_read_buffers_stay_off_the_stack() {
        let content = "line\r\n".repeat(BUF_SIZE);
        let scan = stack_depth_at_callback(|on_data| {
            scan_file_and_feed(&mut content.as_bytes(), true, |_| on_data()).unwrap();
        });
        let normalize = stack_depth_at_callback(|on_data| {
            stream_normalized(&mut content.as_bytes(), |_| on_data()).unwrap();
        });

        assert!((1..BUF_SIZE).contains(&scan), "scan used {scan} bytes");
        assert!(
            (1..BUF_SIZE).contains(&normalize),
            "normalize used {normalize} bytes"
        );
    }

    #[test]
    fn test_read_buffers_reused_across_calls() {
        let content = b"hello\r\nworld\r\n";
        let mut first_scan_ptr = 0usize;
        let mut second_scan_ptr = 0usize;
        scan_file_and_feed(&mut &content[..], true, |chunk| {
            first_scan_ptr = chunk.as_ptr().addr();
        })
        .unwrap();
        scan_file_and_feed(&mut &content[..], true, |chunk| {
            second_scan_ptr = chunk.as_ptr().addr();
        })
        .unwrap();
        assert_ne!(first_scan_ptr, 0);
        assert_eq!(first_scan_ptr, second_scan_ptr);

        let mut first_out_ptr = 0usize;
        let mut second_out_ptr = 0usize;
        stream_normalized(&mut &content[..], |chunk| {
            first_out_ptr = chunk.as_ptr().addr();
        })
        .unwrap();
        stream_normalized(&mut &content[..], |chunk| {
            second_out_ptr = chunk.as_ptr().addr();
        })
        .unwrap();
        assert_ne!(first_out_ptr, 0);
        assert_eq!(first_out_ptr, second_out_ptr);
    }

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
        let mut content = vec![b'x'; BUF_SIZE - 1];
        content.push(b'\r');
        content.push(b'y');
        std::fs::write(path.as_std_path(), &content).unwrap();

        let mut f = std::fs::File::open(path.as_std_path()).unwrap();
        let scan = scan_file(&mut f, false).unwrap();
        assert_eq!(
            scan.crlf_count, 0,
            "standalone \\r at chunk boundary must not be counted as CRLF"
        );
    }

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

    #[test]
    fn test_hash_binary_file_with_auto_is_raw() {
        let (_tmp, root) = tmp_dir();
        let path = root.join_component("binary.bin");
        let content = vec![0x00, b'\r', b'\n', 0xFF, 0xFE];
        std::fs::write(path.as_std_path(), &content).unwrap();

        let auto_result = hash_file_as_git_blob(&path, TextAttr::Auto)
            .unwrap()
            .unwrap();

        let raw_result = hash_file_as_git_blob(&path, TextAttr::Unspecified)
            .unwrap()
            .unwrap();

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

        assert_eq!(auto_hash, set_hash);

        let raw_hash = hash_file_as_git_blob(&path, TextAttr::Unspecified)
            .unwrap()
            .unwrap();
        assert_ne!(
            auto_hash, raw_hash,
            "normalized hash should differ from raw for CRLF content"
        );
    }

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
