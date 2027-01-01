#![allow(clippy::unwrap_used)]

mod allowances;
mod links;
mod rootless;
pub(crate) mod trees;

use std::{io::Write, mem::discriminant};

use sha2::{Digest, Sha256};
use tar::{
    EntryType as Kind,
    EntryType::{Directory, Regular},
};
use turborepo_download::ExpectedSha256;

use super::{Error::*, Format::*, *};

pub(super) fn fixture_permissions(path: &std::path::Path, mode: u32) {
    #[cfg(unix)]
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    #[cfg(not(unix))]
    let _ = (path, mode);
}

pub(super) fn verified(bytes: Vec<u8>) -> VerifiedArtifact {
    let digest = ExpectedSha256::from_hex(&hex::encode(Sha256::digest(&bytes))).unwrap();
    VerifiedArtifact::verify_bytes(bytes, digest).unwrap()
}
pub(super) fn limits() -> Limits {
    Limits::new(32 * 1024, 32, 240, 8).unwrap()
}
fn layout<'a>(files: &'a [&'a str]) -> Layout<'a> {
    Layout {
        root: "pkg",
        required_files: files,
    }
}
pub(super) fn unpack(
    bytes: Vec<u8>,
    format: Format,
    limits: Limits,
) -> Result<ExtractedArtifact, Error> {
    extract(&verified(bytes), format, limits, layout(&["bin/tool"]))
}
pub(super) fn assert_err(result: Result<ExtractedArtifact, Error>, expected: Error) {
    match result {
        Ok(_) => panic!("expected {expected}"),
        Err(actual) => assert_eq!(discriminant(&actual), discriminant(&expected), "{actual}"),
    }
}
pub(super) fn rejected(bytes: Vec<u8>, format: Format, limits: Limits, expected: Error) {
    assert_err(unpack(bytes, format, limits), expected);
}
pub(super) struct StagedFixture {
    _surrounding: Option<TempDir>,
    sentinel: Option<PathBuf>,
    pub(super) path: PathBuf,
    pub(super) tree: Tree,
}
impl StagedFixture {
    pub(super) fn new(with_sentinel: bool) -> Self {
        let (surrounding, sentinel, staging) = if with_sentinel {
            let surrounding = tempfile::tempdir().unwrap();
            fixture_permissions(surrounding.path(), 0o700);
            let sentinel = surrounding.path().join("sentinel");
            fs::write(&sentinel, b"unchanged").unwrap();
            fixture_permissions(&sentinel, 0o600);
            let staging = tempfile::Builder::new()
                .tempdir_in(surrounding.path())
                .unwrap();
            (Some(surrounding), Some(sentinel), staging)
        } else {
            (None, None, tempfile::tempdir().unwrap())
        };
        fixture_permissions(staging.path(), 0o700);
        let path = staging.path().to_owned();
        let tree = Tree {
            staging,
            root: "pkg".into(),
            rootless: false,
            nodes: BTreeMap::new(),
            limits: limits(),
            bytes: 0,
            excluded: Vec::new(),
            name_residue: false,
            case_sensitive: None,
        };
        Self {
            _surrounding: surrounding,
            sentinel,
            path,
            tree,
        }
    }

    pub(super) fn assert_sentinel_unchanged(&self) {
        let sentinel = self.sentinel.as_ref().expect("fixture has no sentinel");
        assert_eq!(fs::read(sentinel).unwrap(), b"unchanged");
    }

    pub(super) fn drop_and_assert_cleaned(self) {
        let path = self.path;
        drop(self.tree);
        assert!(!path.exists());
    }
}
fn tar(entries: &[(&str, Kind, &[u8])]) -> Vec<u8> {
    tar_with_links(
        &entries
            .iter()
            .map(|&(name, kind, data)| (name, kind, data, "tool"))
            .collect::<Vec<_>>(),
    )
}
type TarEntry<'a> = (&'a str, Kind, &'a [u8], &'a str);
fn tar_with_links(entries: &[TarEntry<'_>]) -> Vec<u8> {
    let mut builder = tar::Builder::new(Vec::new());
    for (name, kind, data, target) in entries {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(*kind);
        header.set_mode(0o6755);
        header.set_size(data.len() as u64);
        header.as_mut_bytes()[..100].fill(0);
        header.as_mut_bytes()[..name.len()].copy_from_slice(name.as_bytes());
        if kind.is_symlink() || kind.is_hard_link() {
            let field = &mut header.as_old_mut().linkname;
            field[..target.len()].copy_from_slice(target.as_bytes());
        }
        header.set_cksum();
        builder.append(&header, *data).unwrap();
    }
    builder.into_inner().unwrap()
}
fn gzip(bytes: &[u8]) -> Vec<u8> {
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(bytes).unwrap();
    encoder.finish().unwrap()
}
fn xz(bytes: &[u8]) -> Vec<u8> {
    let options = lzma_rust2::XzOptions::with_preset(0);
    let mut encoder = lzma_rust2::XzWriter::new(Vec::new(), options).unwrap();
    encoder.write_all(bytes).unwrap();
    encoder.finish().unwrap()
}
pub(crate) fn put_le(bytes: &mut [u8], at: usize, value: u32, width: usize) {
    bytes[at..at + width].copy_from_slice(&value.to_le_bytes()[..width]);
}
pub(crate) fn zip(entries: &[(&str, u32, &[u8])], deflate: bool, descriptor: bool) -> Vec<u8> {
    let mut bytes = Vec::new();
    let mut central = Vec::new();
    for &(name, mode, data) in entries {
        let mut encoder =
            flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(data).unwrap();
        let payload = if deflate {
            encoder.finish().unwrap()
        } else {
            data.to_vec()
        };
        let (offset, crc) = (bytes.len(), crc32fast::hash(data));
        let flags = if descriptor { 8 } else { 0 };
        let method = if deflate { 8 } else { 0 };
        let mut header = [0; 30];
        put_le(&mut header, 0, 0x04034b50, 4);
        put_le(&mut header, 4, 20, 2);
        put_le(&mut header, 6, flags, 2);
        put_le(&mut header, 8, method, 2);
        if !descriptor {
            put_le(&mut header, 14, crc, 4);
            put_le(&mut header, 18, payload.len() as u32, 4);
            put_le(&mut header, 22, data.len() as u32, 4);
        }
        put_le(&mut header, 26, name.len() as u32, 2);
        bytes.extend(header);
        bytes.extend(name.as_bytes());
        bytes.extend(&payload);
        if descriptor {
            bytes.extend(0x08074b50u32.to_le_bytes());
            bytes.extend(crc.to_le_bytes());
            bytes.extend((payload.len() as u32).to_le_bytes());
            bytes.extend((data.len() as u32).to_le_bytes());
        }
        let mut header = [0; 46];
        put_le(&mut header, 0, 0x02014b50, 4);
        put_le(&mut header, 4, 0x0314, 2);
        put_le(&mut header, 6, 20, 2);
        put_le(&mut header, 8, flags, 2);
        put_le(&mut header, 10, method, 2);
        put_le(&mut header, 16, crc, 4);
        put_le(&mut header, 20, payload.len() as u32, 4);
        put_le(&mut header, 24, data.len() as u32, 4);
        put_le(&mut header, 28, name.len() as u32, 2);
        put_le(&mut header, 38, mode << 16, 4);
        put_le(&mut header, 42, offset as u32, 4);
        central.extend(header);
        central.extend(name.as_bytes());
    }
    let mut footer = [0; 22];
    put_le(&mut footer, 0, 0x06054b50, 4);
    put_le(&mut footer, 8, entries.len() as u32, 2);
    put_le(&mut footer, 10, entries.len() as u32, 2);
    put_le(&mut footer, 12, central.len() as u32, 4);
    put_le(&mut footer, 16, bytes.len() as u32, 4);
    bytes.extend(central);
    bytes.extend(footer);
    bytes
}
fn valid_tar() -> Vec<u8> {
    tar(&[("pkg/bin/tool", Regular, b"tool")])
}

#[test]
fn unsafe_portable_names_on_all_hosts() {
    let lim = limits();
    for name in concat!(
        "../tool;/pkg/bin/tool;C:/tool;C:tool;pkg/../tool;pkg/./tool;pkg//tool;",
        r"pkg\tool;\\host\share;\\?\C:\tool;pkg/tool:stream;",
        "pkg/NUL.txt;pkg/con .txt;pkg/COM1;pkg/lPt9.log;pkg/CONIN$;pkg/CONOUT$;",
        "pkg/CLOCK$;pkg/COM².txt;pkg/tool.;pkg/tool ;pkg/PROGRA~1;",
        "pkg/a\0b;pkg/é;pkg/tool?;pkg/a\nb"
    )
    .split(';')
    {
        assert!(
            matches!(portable_path(name.as_bytes(), false, lim), Err(UnsafePath)),
            "expected UnsafePath for {name:?}"
        );
    }
    // Verify each wire format routes entry names through portable_path and
    // raw-header checks without silent normalization.
    for name in ["../tool", r"pkg\tool", "pkg/a\0b", "pkg/NUL.txt", "pkg/é"] {
        let raw_tar = tar(&[(name, Regular, b"")]);
        rejected(raw_tar.clone(), Tar, lim, UnsafePath);
        rejected(gzip(&raw_tar), TarGz, lim, UnsafePath);
        rejected(xz(&raw_tar), TarXz, lim, UnsafePath);
        rejected(zip(&[(name, 0, b"")], false, false), Zip, lim, UnsafePath);
    }
}
#[test]
fn links_and_special_metadata_are_explicitly_unsupported() {
    for kind in [Kind::Link, Kind::GNULongLink] {
        let bytes = tar(&[("pkg/bin/tool", Regular, b"x"), ("pkg/bin/npm", kind, b"")]);
        rejected(bytes, Tar, limits(), UnsupportedLink);
    }
    let diagnostic = UnsupportedLink.to_string();
    assert!(diagnostic.contains("hard links"));
    for kind in [
        Kind::Fifo,
        Kind::Char,
        Kind::Block,
        Kind::GNUSparse,
        Kind::XHeader,
        Kind::XGlobalHeader,
    ] {
        let bytes = tar(&[("pkg/special", kind, b"")]);
        rejected(bytes, Tar, limits(), UnsupportedEntry);
    }
}
#[test]
fn case_collisions_duplicates_and_parent_conflicts() {
    for names in [
        ["pkg/bin/tool", "pkg/bin/tool"],
        ["pkg/Bin/tool", "pkg/bin/other"],
        ["pkg/bin", "pkg/bin/tool"],
    ] {
        let bytes = tar(&names.map(|n| (n, Regular, b"x".as_slice())));
        rejected(bytes, Tar, limits(), PathConflict);
    }
    let explicit = tar(&[
        ("pkg/bin/tool", Regular, b"x"),
        ("pkg/bin/", Directory, b""),
    ]);
    assert!(unpack(explicit, Tar, limits()).is_ok());
    let duplicate = tar(&[("pkg/", Directory, b""), ("pkg/", Directory, b"")]);
    rejected(duplicate, Tar, limits(), PathConflict);
}
#[test]
fn limits_and_expected_layout() {
    for invalid in [
        (0, 1, 1, 1),
        (usize::MAX, 1, 1, 1),
        (1, 0, 1, 1),
        (1, 1, 0, 1),
        (1, 1, 2, 1),
        (1, 1, 1, 0),
    ] {
        assert!(Limits::new(invalid.0, invalid.1, invalid.2, invalid.3).is_err());
    }
    for small in [
        Limits::new(100, 32, 80, 8),
        Limits::new(32768, 2, 240, 8),
        Limits::new(32768, 32, 8, 8),
        Limits::new(32768, 32, 240, 2),
    ] {
        rejected(valid_tar(), Tar, small.unwrap(), LimitExceeded);
    }
    let bytes = valid_tar();
    let exact = Limits::new(bytes.len(), 3, 12, 3).unwrap();
    assert!(unpack(bytes, Tar, exact).is_ok());
    for name in ["other/bin/tool", "pkg/bin/other", "pkg"] {
        rejected(tar(&[(name, Regular, b"")]), Tar, limits(), LayoutMismatch);
    }
    let directory = tar(&[("pkg/bin/tool", Directory, b"")]);
    rejected(directory, Tar, limits(), LayoutMismatch);
    let empty_entries = tar(&[
        ("pkg/a", Regular, b""),
        ("pkg/b", Regular, b""),
        ("pkg/c", Regular, b""),
    ]);
    let small = Limits::new(32768, 2, 240, 8).unwrap();
    rejected(empty_entries, Tar, small, LimitExceeded);
    for layout in [
        Layout {
            root: "pkg/sub",
            required_files: &["bin/tool"],
        },
        layout(&[]),
    ] {
        assert!(matches!(
            extract(&verified(valid_tar()), Tar, limits(), layout),
            Err(LayoutMismatch)
        ));
    }
}
#[test]
fn decompression_limits_checksum_and_truncation() {
    let compressed = gzip(&valid_tar());
    let small = Limits::new(compressed.len() - 1, 32, 12, 8).unwrap();
    rejected(compressed, TarGz, small, LimitExceeded);
    let archive = tar(&[("pkg/bin/tool", Regular, &vec![0; 32769])]);
    rejected(gzip(&archive), TarGz, limits(), LimitExceeded);
    let mut corrupt = valid_tar();
    corrupt[0] ^= 1;
    rejected(corrupt, Tar, limits(), InvalidArchive);
    rejected(valid_tar()[..1024].to_vec(), Tar, limits(), InvalidArchive);
    rejected(valid_tar()[..513].to_vec(), Tar, limits(), InvalidArchive);
    let mut trailing = valid_tar();
    trailing.extend_from_slice(&[1; 512]);
    rejected(trailing, Tar, limits(), InvalidArchive);
    let mut crc = gzip(&valid_tar());
    let index = crc.len() - 8;
    crc[index] ^= 1;
    rejected(crc, TarGz, limits(), InvalidArchive);
    let mut truncated = gzip(&valid_tar());
    truncated.pop();
    rejected(truncated, TarGz, limits(), InvalidArchive);
    let mut multi = gzip(&valid_tar());
    multi.extend_from_slice(&gzip(&vec![0; 32769]));
    rejected(multi, TarGz, limits(), LimitExceeded);
}
#[test]
fn bounded_gnu_long_names_and_trusted_digest() {
    let relative = format!("{}/data", "a".repeat(110));
    let mut builder = tar::Builder::new(Vec::new());
    let mut header = tar::Header::new_gnu();
    header.set_size(0);
    header.set_mode(0o600);
    builder
        .append_data(&mut header, format!("pkg/{relative}"), io::empty())
        .unwrap();
    let long = builder.into_inner().unwrap();
    assert!(extract(&verified(long.clone()), Tar, limits(), layout(&[&relative])).is_ok());
    let small = Limits::new(32768, 32, 16, 8).unwrap();
    rejected(long, Tar, small, LimitExceeded);
    let orphan = tar(&[("././@LongLink", Kind::GNULongName, b"pkg/bin/tool\0")]);
    rejected(orphan, Tar, limits(), InvalidArchive);
    let escape = tar(&[
        ("././@LongLink", Kind::GNULongName, b"pkg/../tool\0"),
        ("pkg/bin/tool", Regular, b""),
    ]);
    rejected(escape, Tar, limits(), UnsafePath);
    let records = tar(&[
        ("././@LongLink", Kind::GNULongName, b"pkg/bin/tool\0"),
        ("pkg/bin/tool", Regular, b"tool"),
        ("pkg/", Directory, b""),
        ("pkg/bin/", Directory, b""),
    ]);
    let small = Limits::new(32768, 3, 240, 8).unwrap();
    rejected(records, Tar, small, LimitExceeded);
    let digest = ExpectedSha256::from_hex(&"00".repeat(32)).unwrap();
    assert!(matches!(
        VerifiedArtifact::verify_bytes(valid_tar(), digest),
        Err(turborepo_download::Error::DigestMismatch)
    ));
}
#[test]
fn ustar_raw_paths_are_not_silently_normalized() {
    for (name, prefix) in [
        ("pkg/bin/tool", ""),
        ("pkg\\bin\\tool", ""),
        ("tool", "pkg/bin"),
        ("tool", "pkg\\bin"),
    ] {
        let mut header = tar::Header::new_ustar();
        header.set_mode(0o755);
        header.set_size(0);
        let ustar = header.as_ustar_mut().unwrap();
        ustar.name[..name.len()].copy_from_slice(name.as_bytes());
        ustar.prefix[..prefix.len()].copy_from_slice(prefix.as_bytes());
        header.set_cksum();
        let mut builder = tar::Builder::new(Vec::new());
        builder.append(&header, io::empty()).unwrap();
        let bytes = builder.into_inner().unwrap();
        if name.contains('\\') || prefix.contains('\\') {
            rejected(bytes, Tar, limits(), UnsafePath);
        } else {
            assert!(unpack(bytes, Tar, limits()).is_ok());
        }
    }
}
#[test]
fn raw_sizes_are_checked_completely_before_processing() {
    let data = b"pkg/bin/tool\0".as_slice();
    let file = ("pkg/bin/tool", Regular, b"tool".as_slice());
    let name = ("././@LongLink", Kind::GNULongName, data);
    for entries in [vec![file], vec![name, file]] {
        let base = tar(&entries);
        for case in 0..8 {
            let mut bytes = base.clone();
            let mut header = tar::Header::from_byte_slice(&bytes[..512]).clone();
            let len = header.size().unwrap() as u8;
            let mut field = [0; 12];
            field[0] = 0x80;
            field[11] = len;
            match case {
                1..=4 => field[case - 1] |= 1,
                5 => field[0] = 0xff,
                6 => {
                    field = [0; 12];
                    let bad = format!("{len:o}\0x");
                    field[..bad.len()].copy_from_slice(bad.as_bytes());
                }
                7 => {
                    field = header.as_old().size;
                    field[0] = b'+';
                }
                _ => {}
            }
            header.as_old_mut().size = field;
            header.set_cksum();
            bytes[..512].copy_from_slice(header.as_bytes());
            if case == 0 {
                assert!(unpack(bytes, Tar, limits()).is_ok());
            } else {
                rejected(bytes, Tar, limits(), InvalidArchive);
            }
        }
    }
}
#[test]
fn destination_copy_errors_keep_their_io_kind() {
    let result = copy_payload(b"tool".as_slice(), &mut [][..]);
    assert!(matches!(result, Err(Io { source: e, .. }) if e.kind() == io::ErrorKind::WriteZero));
}
#[test]
fn failure_cleanup_and_no_surrounding_writes() {
    let tar_fixture = tar(&[
        ("pkg/bin/tool", Regular, b"x"),
        ("../sentinel", Regular, b"changed"),
    ]);
    let zip_fixture = zip(
        &[("pkg/bin/tool", 0, b"x"), ("../sentinel", 0, b"changed")],
        true,
        false,
    );
    for (format, fixture) in [(Tar, tar_fixture), (Zip, zip_fixture)] {
        let mut staged = StagedFixture::new(true);
        let result = match format {
            Tar => extract_tar(&fixture, &mut staged.tree),
            Zip => crate::zip::extract_zip(&fixture, &mut staged.tree),
            _ => unreachable!(),
        };
        assert!(matches!(result, Err(UnsafePath)));
        staged.assert_sentinel_unchanged();
        assert!(staged.path.join("pkg/bin/tool").exists());
        staged.drop_and_assert_cleaned();
    }
}
type PaxEntry<'a> = (&'a str, Kind, &'a [u8], &'a [(&'a str, &'a [u8])]);
fn pax_tar(entries: &[PaxEntry<'_>]) -> Vec<u8> {
    let mut builder = tar::Builder::new(Vec::new());
    for &(name, kind, data, pax) in entries {
        if !pax.is_empty() {
            builder.append_pax_extensions(pax.iter().copied()).unwrap();
        }
        if name.is_empty() {
            continue;
        }
        let link = kind.is_symlink() || kind.is_hard_link();
        let mut header = tar::Header::new_ustar();
        header.set_entry_type(kind);
        header.set_mode(0o644);
        header.set_size(if link { 0 } else { data.len() as u64 });
        header.set_path(name).unwrap();
        if link {
            header
                .set_link_name(std::str::from_utf8(data).unwrap())
                .unwrap();
        }
        header.set_cksum();
        builder
            .append(&header, if link { &[][..] } else { data })
            .unwrap();
    }
    builder.into_inner().unwrap()
}
fn unpack_excluding(
    bytes: Vec<u8>,
    required: &[&str],
    excluded: &'static [&'static str],
) -> Result<ExtractedArtifact, Error> {
    extract_excluding(&verified(bytes), Tar, limits(), layout(required), excluded)
}
const TOOL: PaxEntry<'static> = ("pkg/bin/tool", Regular, b"tool", &[]);
const UTF8: &[(&str, &[u8])] = &[("path", "pkg/test/\u{de}x.go".as_bytes())];

#[test]
fn excluded_subtrees_skip_pax_named_entries_without_writing() {
    let archive = pax_tar(&[
        TOOL,
        ("pkg/test/a.txt", Regular, b"skipped", &[]),
        ("pkg/test/x.go", Regular, b"skipped", UTF8),
        ("pkg/testdata/kept", Regular, b"kept", &[]),
    ]);
    let extracted = unpack_excluding(archive.clone(), &["bin/tool"], &["test"]).unwrap();
    assert_eq!(
        fs::read(extracted.root_path().join("bin/tool")).unwrap(),
        b"tool"
    );
    assert!(!extracted.root_path().join("test").exists());
    assert!(extracted.root_path().join("testdata/kept").is_file());
    assert!(matches!(
        unpack_excluding(archive, &["bin/tool"], &[]),
        Err(UnsupportedEntry)
    ));
    let records: [&[(&str, &[u8])]; 4] = [
        &[("path", "pkg/bin/\u{de}x".as_bytes())],
        &[("path", b"pkg/test/../bin/tool".as_slice())],
        &[
            ("path", b"pkg/test/x".as_slice()),
            ("size", b"1".as_slice()),
        ],
        &[("linkpath", b"pkg/test/x".as_slice())],
    ];
    for pax in records {
        let bytes = pax_tar(&[TOOL, ("pkg/test/x", Regular, b"x", pax)]);
        let error = unpack_excluding(bytes, &["bin/tool"], &["test"])
            .err()
            .unwrap();
        assert!(matches!(error, UnsupportedEntry), "{pax:?}: {error}");
    }
    let dangling = pax_tar(&[TOOL, ("", Regular, b"", UTF8)]);
    assert!(matches!(
        unpack_excluding(dangling, &["bin/tool"], &["test"]),
        Err(InvalidArchive)
    ));
    let required = unpack_excluding(valid_tar(), &["bin/tool"], &["bin"]);
    assert!(matches!(required, Err(LayoutMismatch)));
    assert!(matches!(
        unpack_excluding(valid_tar(), &["bin/tool"], &[".."]),
        Err(UnsafePath)
    ));
}
// GNU tar's `--format=pax` writes these for every entry, as in the Linux
// archives of git-lfs.
const TIMES: &[(&str, &[u8])] = &[
    ("mtime", b"1733284836.643153533"),
    ("atime", b"1733284837.135154522"),
    ("ctime", b"1733284836.643153533"),
];

#[test]
fn pax_timestamps_are_ignored_and_the_entry_is_extracted() {
    let entries = [
        ("pkg/bin/", Directory, &b""[..], TIMES),
        ("pkg/bin/tool", Regular, b"tool", TIMES),
        ("pkg/README", Regular, b"readme", &TIMES[..1]),
        ("pkg/plain", Regular, b"plain", &[]),
        #[cfg(unix)]
        ("pkg/bin/alias", Kind::Symlink, b"tool", TIMES),
    ];
    let archive = pax_tar(&entries);
    for (bytes, format) in [(archive.clone(), Tar), (gzip(&archive), TarGz)] {
        let extracted = unpack(bytes, format, limits()).unwrap();
        let read = |path| fs::read(extracted.root_path().join(path)).unwrap();
        assert_eq!(read("bin/tool"), b"tool");
        assert_eq!(read("README"), b"readme");
        assert_eq!(read("plain"), b"plain");
        #[cfg(unix)]
        assert_eq!(read("bin/alias"), b"tool");
    }
    let excluded_path = [TIMES, UTF8].concat();
    let archive = pax_tar(&[
        ("pkg/bin/tool", Regular, b"tool", TIMES),
        ("pkg/test/a", Regular, b"skipped", TIMES),
        ("pkg/test/x.go", Regular, b"skipped", &excluded_path),
    ]);
    let extracted = unpack_excluding(archive, &["bin/tool"], &["test"]).unwrap();
    assert!(extracted.root_path().join("bin/tool").is_file());
    assert!(!extracted.root_path().join("test").exists());
}
#[test]
fn pax_timestamps_do_not_admit_other_records_or_relax_entry_checks() {
    for record in [
        ("path", b"pkg/bin/other".as_slice()),
        ("linkpath", b"other"),
        ("size", b"1"),
        ("GNU.sparse.major", b"1"),
        ("SCHILY.xattr.security.capability", b"x"),
        ("MTIME", b"1"),
    ] {
        for at in 0..=TIMES.len() {
            let mut pax = TIMES.to_vec();
            pax.insert(at, record);
            let bytes = pax_tar(&[("pkg/bin/tool", Regular, b"tool", &pax)]);
            rejected(bytes, Tar, limits(), UnsupportedEntry);
        }
    }
    // The tar crate stops reading records at an empty line; ours must not.
    for records in [
        &b"11 mtime=1\n\n22 path=pkg/bin/other\n"[..],
        b"\n11 mtime=1\n",
        b"11 mtime=1\n\n",
        b"11 mtime=1",
        b"12 mtime=1\n",
    ] {
        let bytes = tar(&[
            ("pkg/pax", Kind::XHeader, records),
            ("pkg/bin/tool", Regular, b"tool"),
        ]);
        rejected(bytes, Tar, limits(), InvalidArchive);
    }
    let orphan = pax_tar(&[TOOL, ("", Regular, b"", TIMES)]);
    rejected(orphan, Tar, limits(), InvalidArchive);
    let repeated = pax_tar(&[
        ("", Regular, b"", TIMES),
        ("pkg/bin/tool", Regular, b"", TIMES),
    ]);
    rejected(repeated, Tar, limits(), InvalidArchive);
    let traversal = tar(&[
        ("pkg/pax", Kind::XHeader, b"11 mtime=1\n"),
        ("pkg/../escape", Regular, b"x"),
    ]);
    rejected(traversal, Tar, limits(), UnsafePath);
    let long = "1".repeat(1024);
    let oversized: &[(&str, &[u8])] = &[("mtime", long.as_bytes())];
    let bytes = pax_tar(&[("pkg/bin/tool", Regular, b"tool", oversized)]);
    rejected(bytes, Tar, limits(), LimitExceeded);
}
#[test]
fn exclusions_are_exact_and_cannot_hide_lookalikes_links_or_other_roots() {
    for name in [
        "pkg/Test/\u{de}x",
        "pkg/testdata/\u{de}x",
        "pkg/bin/test/\u{de}x",
    ] {
        let bytes = pax_tar(&[TOOL, (name, Regular, b"x", &[])]);
        let error = unpack_excluding(bytes, &["bin/tool"], &["test"])
            .err()
            .unwrap();
        assert!(matches!(error, UnsafePath), "{name}: {error}");
    }
    let other: &[(&str, &[u8])] = &[("path", b"other/test/x".as_slice())];
    let bytes = pax_tar(&[TOOL, ("pkg/test/x", Regular, b"x", other)]);
    let error = unpack_excluding(bytes, &["bin/tool"], &["test"])
        .err()
        .unwrap();
    assert!(matches!(error, UnsupportedEntry), "{error}");
    let global = tar(&[
        ("pkg/bin/tool", Regular, b"tool"),
        ("pkg/test/g", Kind::XGlobalHeader, b""),
    ]);
    let error = unpack_excluding(global, &["bin/tool"], &["test"])
        .err()
        .unwrap();
    assert!(matches!(error, UnsupportedEntry), "{error}");
    let hard = pax_tar(&[TOOL, ("pkg/test/x", Kind::Link, b"pkg/bin/tool", UTF8)]);
    let error = unpack_excluding(hard, &["bin/tool"], &["test"])
        .err()
        .unwrap();
    assert!(matches!(error, UnsupportedLink), "{error}");
    #[cfg(unix)]
    {
        let link = pax_tar(&[
            TOOL,
            ("pkg/test/a", Regular, b"a", &[]),
            ("pkg/bin/a", Kind::Symlink, b"../test/a", &[]),
        ]);
        let error = unpack_excluding(link, &["bin/tool"], &["test"])
            .err()
            .unwrap();
        assert!(matches!(error, UnsafeLink), "{error}");
    }
    let error = unpack_excluding(valid_tar(), &["bin/tool"], &[""])
        .err()
        .unwrap();
    assert!(matches!(error, UnsafePath), "{error}");
}
#[test]
fn skipped_entries_keep_name_framing_strict_and_spend_the_entry_budget() {
    let long: PaxEntry<'static> = ("././@LongLink", Kind::GNULongName, b"pkg/test/long\0", &[]);
    let pax: PaxEntry<'static> = ("", Regular, b"", UTF8);
    let x: PaxEntry<'static> = ("pkg/test/x", Regular, b"x", &[]);
    let extracted = unpack_excluding(pax_tar(&[TOOL, long, x]), &["bin/tool"], &["test"]);
    assert!(!extracted.unwrap().root_path().join("test").exists());
    for entries in [
        [TOOL, pax, long, x],
        [TOOL, long, pax, x],
        [TOOL, pax, pax, x],
    ] {
        let error = unpack_excluding(pax_tar(&entries), &["bin/tool"], &["test"])
            .err()
            .unwrap();
        assert!(matches!(error, InvalidArchive), "{entries:?}: {error}");
    }
    let names: Vec<_> = (0..32).map(|i| format!("pkg/test/{i}")).collect();
    let mut entries = vec![TOOL];
    entries.extend(
        names
            .iter()
            .map(|n| (n.as_str(), Regular, &b""[..], &[][..])),
    );
    assert!(unpack_excluding(pax_tar(&entries[..32]), &["bin/tool"], &["test"]).is_ok());
    let error = unpack_excluding(pax_tar(&entries), &["bin/tool"], &["test"])
        .err()
        .unwrap();
    assert!(matches!(error, LimitExceeded), "{error}");
}

#[test]
fn tar_xz_extraction_enforces_integrity_and_limits() {
    let raw = valid_tar();
    let archive = xz(&raw);

    let split = raw.len() / 2;
    let mut multi = xz(&raw[..split]);
    multi.extend_from_slice(&xz(&raw[split..]));
    let extracted = unpack(multi, TarXz, limits()).unwrap();
    let expected = BTreeMap::from([
        ("bin".into(), trees::RestoredEntry::dir()),
        (
            "bin/tool".into(),
            trees::RestoredEntry::file(b"tool", 0o755),
        ),
    ]);
    assert_eq!(trees::snapshot_tree(&extracted.root_path()), expected);

    let tight = Limits::new(raw.len() - 1, 32, 240, 8).unwrap();
    rejected(archive.clone(), TarXz, tight, LimitExceeded);

    rejected(
        b"not an xz stream".to_vec(),
        TarXz,
        limits(),
        InvalidArchive,
    );
    rejected(
        archive[..archive.len() - 1].to_vec(),
        TarXz,
        limits(),
        InvalidArchive,
    );
    let mut corrupted = archive.clone();
    let mid = corrupted.len() / 2;
    corrupted[mid] ^= 0xff;
    rejected(corrupted, TarXz, limits(), InvalidArchive);
    let mut trailing = archive;
    trailing.extend_from_slice(b"junk");
    rejected(trailing, TarXz, limits(), InvalidArchive);

    let traversal = xz(&tar(&[("pkg/../escape", Regular, b"x")]));
    rejected(traversal, TarXz, limits(), UnsafePath);
}
