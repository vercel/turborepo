//! On-disk file names for local cache entries.

use std::sync::atomic::{AtomicU64, Ordering};

use turbopath::{AbsoluteSystemPath, AbsoluteSystemPathBuf};

/// Counter for unique temporary file names within this process.
static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

const TEMP_PREFIX: char = '.';
const TEMP_SUFFIX: &str = ".tmp";

/// Which file of a local cache entry a path or file name belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryFileKind {
    /// `<hash>.tar.zst`
    Archive,
    /// `<hash>-meta.json`
    Metadata,
    /// `<hash>-manifest.json`
    Manifest,
}

impl EntryFileKind {
    const ALL: [Self; 3] = [Self::Archive, Self::Metadata, Self::Manifest];

    pub const fn suffix(self) -> &'static str {
        match self {
            Self::Archive => ".tar.zst",
            Self::Metadata => "-meta.json",
            Self::Manifest => "-manifest.json",
        }
    }
}

/// A parsed local cache entry file name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EntryFile<'a> {
    pub hash: &'a str,
    pub kind: EntryFileKind,
    pub is_temp: bool,
}

/// The on-disk paths for one entry in a local cache directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EntryPaths<'a> {
    cache_dir: &'a AbsoluteSystemPath,
    hash: &'a str,
}

impl<'a> EntryPaths<'a> {
    pub fn new(cache_dir: &'a AbsoluteSystemPath, hash: &'a str) -> Self {
        Self { cache_dir, hash }
    }

    pub fn hash(&self) -> &'a str {
        self.hash
    }

    pub fn archive(&self) -> AbsoluteSystemPathBuf {
        self.path(EntryFileKind::Archive)
    }

    pub fn meta(&self) -> AbsoluteSystemPathBuf {
        self.path(EntryFileKind::Metadata)
    }

    pub fn manifest(&self) -> AbsoluteSystemPathBuf {
        self.path(EntryFileKind::Manifest)
    }

    pub fn path(&self, kind: EntryFileKind) -> AbsoluteSystemPathBuf {
        let suffix = kind.suffix();
        let mut file_name = String::with_capacity(self.hash.len() + suffix.len());
        file_name.push_str(self.hash);
        file_name.push_str(suffix);
        self.cache_dir.join_component(&file_name)
    }
}

/// Parses a file name inside a local cache directory into its entry hash, file
/// kind, and whether it is a temporary write file (`<hash><suffix>` or
/// `.<hash><suffix>.<digits>[.<digits>...].tmp`).
pub fn parse_entry_file_name(name: &str) -> Option<EntryFile<'_>> {
    if name.contains('/') || name.contains('\\') {
        return None;
    }

    let (file_name, is_temp) = if name.starts_with(TEMP_PREFIX) {
        (strip_temp_framing(name)?, true)
    } else {
        (name, false)
    };

    for kind in EntryFileKind::ALL {
        if let Some(hash) = file_name.strip_suffix(kind.suffix())
            && is_valid_entry_hash(hash)
        {
            return Some(EntryFile {
                hash,
                kind,
                is_temp,
            });
        }
    }

    None
}

/// Generates a unique temporary sibling path for an atomic write to
/// `final_path`, formatted as `.<file_name>.<pid>.<counter>.tmp`.
pub(crate) fn generate_temp_path(final_path: &AbsoluteSystemPath) -> AbsoluteSystemPathBuf {
    let file_name = final_path.file_name().unwrap_or("cache");
    let unique_id = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let temp_name = format!(
        "{TEMP_PREFIX}{file_name}.{}.{unique_id}{TEMP_SUFFIX}",
        std::process::id()
    );
    final_path
        .parent()
        .unwrap_or(final_path)
        .join_component(&temp_name)
}

/// Whether `name` ends with the temporary file suffix (`.tmp`), including
/// legacy temporary names from older releases that eviction still cleans up.
pub(crate) fn is_temp_file_name(name: &str) -> bool {
    name.ends_with(TEMP_SUFFIX)
}

fn is_valid_entry_hash(hash: &str) -> bool {
    !hash.is_empty() && !hash.starts_with('.')
}

fn strip_temp_framing(name: &str) -> Option<&str> {
    let inner = name.strip_prefix(TEMP_PREFIX)?.strip_suffix(TEMP_SUFFIX)?;
    let mut split_at = inner.len();
    while let Some(dot) = inner[..split_at].rfind('.') {
        let segment = &inner[dot + 1..split_at];
        if segment.is_empty() || !segment.bytes().all(|b| b.is_ascii_digit()) {
            break;
        }
        split_at = dot;
    }
    (split_at < inner.len()).then_some(&inner[..split_at])
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;
    use turbopath::AbsoluteSystemPath;

    use super::*;

    #[test]
    fn entry_paths_pin_exact_on_disk_file_names() {
        let dir = tempdir().unwrap();
        let cache_dir = AbsoluteSystemPath::from_std_path(dir.path()).unwrap();
        let paths = EntryPaths::new(cache_dir, "0123456789abcdef");

        assert_eq!(paths.hash(), "0123456789abcdef");
        assert_eq!(
            paths.archive(),
            cache_dir.join_component("0123456789abcdef.tar.zst")
        );
        assert_eq!(
            paths.meta(),
            cache_dir.join_component("0123456789abcdef-meta.json")
        );
        assert_eq!(
            paths.manifest(),
            cache_dir.join_component("0123456789abcdef-manifest.json")
        );
        assert_eq!(paths.path(EntryFileKind::Archive), paths.archive());
        assert_eq!(paths.path(EntryFileKind::Metadata), paths.meta());
        assert_eq!(paths.path(EntryFileKind::Manifest), paths.manifest());
    }

    #[test]
    fn parse_entry_file_name_round_trips_entry_and_temp_paths() {
        let dir = tempdir().unwrap();
        let cache_dir = AbsoluteSystemPath::from_std_path(dir.path()).unwrap();
        let hash = "0123456789abcdef";
        let paths = EntryPaths::new(cache_dir, hash);

        for kind in EntryFileKind::ALL {
            let final_path = paths.path(kind);
            let final_name = final_path.file_name().unwrap();
            assert_eq!(
                parse_entry_file_name(final_name),
                Some(EntryFile {
                    hash,
                    kind,
                    is_temp: false,
                }),
                "{final_name}"
            );

            let temp_path = generate_temp_path(&final_path);
            let temp_name = temp_path.file_name().unwrap();
            assert!(is_temp_file_name(temp_name), "{temp_name}");
            assert_eq!(
                parse_entry_file_name(temp_name),
                Some(EntryFile {
                    hash,
                    kind,
                    is_temp: true,
                }),
                "{temp_name}"
            );
        }
    }

    #[test]
    fn parse_entry_file_name_accepts_single_and_multi_segment_temp_tags() {
        assert_eq!(
            parse_entry_file_name(".0123456789abcdef-meta.json.4711.tmp"),
            Some(EntryFile {
                hash: "0123456789abcdef",
                kind: EntryFileKind::Metadata,
                is_temp: true,
            })
        );
        assert_eq!(
            parse_entry_file_name(".0123456789abcdef.tar.zst.4711.3.tmp"),
            Some(EntryFile {
                hash: "0123456789abcdef",
                kind: EntryFileKind::Archive,
                is_temp: true,
            })
        );
        assert_eq!(
            parse_entry_file_name(".some_hash-manifest.json.12345.0.tmp"),
            Some(EntryFile {
                hash: "some_hash",
                kind: EntryFileKind::Manifest,
                is_temp: true,
            })
        );
    }

    #[test]
    fn parse_entry_file_name_rejects_malformed_and_unrelated_names() {
        for name in [
            "",
            "notes.txt",
            "meta.json",
            ".tar.zst",
            "-meta.json",
            "-manifest.json",
            "0123456789abcdef",
            "0123456789abcdef.json",
            "0123456789abcdef.tar.zst.bak",
            // Leading dot belongs only to temporary files.
            ".0123456789abcdef.tar.zst",
            ".0123456789abcdef-meta.json",
            ".0123456789abcdef-manifest.json",
            // Temporary files must carry the leading dot.
            "0123456789abcdef.tar.zst.4711.tmp",
            "0123456789abcdef-manifest.json.tmp",
            // Temporary files require a dot-separated numeric tag before `.tmp`.
            ".0123456789abcdef.tar.zst.tmp",
            ".0123456789abcdef.tar.zstfoo.tmp",
            ".0123456789abcdef.tar.zst.notes.tmp",
            ".0123456789abcdef.tar.zst..4711.tmp",
            // Empty or dot-prefixed hashes are invalid.
            "..tar.zst.4711.tmp",
            "..0123456789abcdef.tar.zst.4711.tmp",
            // Paths with directory separators are not file names.
            "cache/0123456789abcdef.tar.zst",
            "cache\\0123456789abcdef.tar.zst",
        ] {
            assert_eq!(parse_entry_file_name(name), None, "{name}");
        }
    }

    #[test]
    fn parse_entry_file_name_strips_suffix_only_once() {
        assert_eq!(
            parse_entry_file_name("0123456789abcdef.tar.zst.tar.zst"),
            Some(EntryFile {
                hash: "0123456789abcdef.tar.zst",
                kind: EntryFileKind::Archive,
                is_temp: false,
            })
        );
    }
}
