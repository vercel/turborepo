//! Minimal reader for the Git index file (`.git/index`, versions 2, 3 and 4).
//!
//! Only the fields turborepo's repo index needs are decoded: each entry's stat
//! data, mode, blob oid, path, skip-worktree and intent-to-add flags, plus the
//! `TREE` extension's cache-tree root and the sparse marker.

use std::{
    cmp::Ordering,
    ops::Range,
    time::{SystemTime, UNIX_EPOCH},
};

pub(crate) const MODE_DIR: u32 = 0o040000;
pub(crate) const MODE_FILE: u32 = 0o100644;
pub(crate) const MODE_FILE_EXECUTABLE: u32 = 0o100755;
pub(crate) const MODE_SYMLINK: u32 = 0o120000;
pub(crate) const MODE_COMMIT: u32 = 0o160000;

const HASH_LEN: usize = 20;
const ENTRY_FIXED_LEN: usize = 10 * 4 + HASH_LEN + 2;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct StatTime {
    pub secs: u32,
    pub nsecs: u32,
}

impl StatTime {
    #[cfg(windows)]
    pub(crate) fn from_system_time(time: SystemTime) -> Option<Self> {
        let duration = time.duration_since(UNIX_EPOCH).ok()?;
        Some(Self {
            secs: duration.as_secs() as u32,
            nsecs: duration.subsec_nanos(),
        })
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct IndexStat {
    pub ctime: StatTime,
    pub mtime: StatTime,
    pub dev: u32,
    pub ino: u32,
    pub uid: u32,
    pub gid: u32,
    pub size: u32,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct StatOptions {
    pub trust_ctime: bool,
    pub check_stat: bool,
    pub use_nsec: bool,
    pub use_stdev: bool,
}

impl IndexStat {
    /// Read stat data in the form Git records from filesystem metadata.
    pub(crate) fn from_fs(metadata: &std::fs::Metadata) -> Self {
        #[cfg(not(windows))]
        {
            use std::os::unix::fs::MetadataExt;
            Self {
                ctime: StatTime {
                    secs: metadata.ctime() as u32,
                    nsecs: metadata.ctime_nsec() as u32,
                },
                mtime: StatTime {
                    secs: metadata.mtime() as u32,
                    nsecs: metadata.mtime_nsec() as u32,
                },
                dev: metadata.dev() as u32,
                ino: metadata.ino() as u32,
                uid: metadata.uid(),
                gid: metadata.gid(),
                size: metadata.len() as u32,
            }
        }
        #[cfg(windows)]
        {
            Self {
                mtime: metadata
                    .modified()
                    .ok()
                    .and_then(StatTime::from_system_time)
                    .unwrap_or_default(),
                ctime: metadata
                    .created()
                    .ok()
                    .and_then(StatTime::from_system_time)
                    .unwrap_or_default(),
                dev: 0,
                ino: 0,
                uid: 0,
                gid: 0,
                size: metadata.len() as u32,
            }
        }
    }

    /// Compare against a recorded index entry's stat data. Mirrors Git's
    /// index stat check as configured by the given options.
    pub(crate) fn matches(&self, other: &Self, options: StatOptions) -> bool {
        if self.mtime.secs != other.mtime.secs {
            return false;
        }
        if options.check_stat && options.use_nsec && self.mtime.nsecs != other.mtime.nsecs {
            return false;
        }
        if self.size != other.size {
            return false;
        }
        if options.trust_ctime {
            if self.ctime.secs != other.ctime.secs {
                return false;
            }
            if options.check_stat && options.use_nsec && self.ctime.nsecs != other.ctime.nsecs {
                return false;
            }
        }
        if options.check_stat {
            if options.use_stdev && self.dev != other.dev {
                return false;
            }
            self.ino == other.ino && self.gid == other.gid && self.uid == other.uid
        } else {
            true
        }
    }

    /// An entry is racy when its mtime is not older than the index file.
    pub(crate) fn is_racy(&self, timestamp: IndexTimestamp, options: StatOptions) -> bool {
        match timestamp.secs.cmp(&i64::from(self.mtime.secs)) {
            Ordering::Less => true,
            Ordering::Equal if options.use_nsec && options.check_stat => {
                timestamp.nsecs <= self.mtime.nsecs
            }
            Ordering::Equal => true,
            Ordering::Greater => false,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct IndexTimestamp {
    secs: i64,
    nsecs: u32,
}

impl IndexTimestamp {
    fn from_system_time(time: SystemTime) -> Self {
        match time.duration_since(UNIX_EPOCH) {
            Ok(duration) => Self {
                secs: duration.as_secs() as i64,
                nsecs: duration.subsec_nanos(),
            },
            Err(err) => {
                let duration = err.duration();
                let mut secs = -(duration.as_secs() as i64);
                let mut nsecs = duration.subsec_nanos();
                if nsecs > 0 {
                    secs -= 1;
                    nsecs = 1_000_000_000 - nsecs;
                }
                Self { secs, nsecs }
            }
        }
    }
}

pub(crate) struct IndexEntry {
    pub stat: IndexStat,
    pub mode: u32,
    pub oid: [u8; HASH_LEN],
    pub intent_to_add: bool,
    pub skip_worktree: bool,
    path: Range<usize>,
}

impl IndexEntry {
    pub(crate) fn path<'a>(&self, index: &'a GitIndex) -> &'a [u8] {
        &index.path_backing[self.path.clone()]
    }

    pub(crate) fn is_submodule(&self) -> bool {
        self.mode == MODE_COMMIT
    }
}

pub(crate) struct TreeRoot {
    pub name: Vec<u8>,
    pub oid: [u8; HASH_LEN],
    pub num_entries: Option<u32>,
}

pub(crate) struct GitIndex {
    pub entries: Vec<IndexEntry>,
    path_backing: Vec<u8>,
    timestamp: IndexTimestamp,
    is_sparse: bool,
    tree: Option<TreeRoot>,
}

impl GitIndex {
    pub(crate) fn open(path: &std::path::Path) -> Result<Self, String> {
        use std::io::Read;

        let mut file = std::fs::File::open(path).map_err(|err| err.to_string())?;
        let metadata = file.metadata().map_err(|err| err.to_string())?;
        let timestamp = IndexTimestamp::from_system_time(metadata.modified().unwrap_or(UNIX_EPOCH));
        let mut data = Vec::with_capacity(metadata.len() as usize);
        file.read_to_end(&mut data).map_err(|err| err.to_string())?;
        Self::from_bytes(&data, timestamp)
    }

    fn from_bytes(data: &[u8], timestamp: IndexTimestamp) -> Result<Self, String> {
        if data.len() < 12 + HASH_LEN {
            return Err("file is too small for an index header".into());
        }
        if &data[..4] != b"DIRC" {
            return Err("signature mismatch".into());
        }
        let version = read_u32(data, 4)?;
        if !(2..=4).contains(&version) {
            return Err(format!("unsupported index version {version}"));
        }
        let num_entries = read_u32(data, 8)? as usize;

        let mut pos = 12usize;
        let mut entries = Vec::with_capacity(num_entries);
        let mut path_backing = Vec::with_capacity(data.len() / 2);
        let mut delta_buf = Vec::new();
        let mut last_path: Option<Range<usize>> = None;
        let mut is_sparse = false;
        let has_delta_paths = version == 4;

        for index in 0..num_entries {
            let entry_start = pos;
            if data.len() < pos + ENTRY_FIXED_LEN {
                return Err(format!("could not parse entry at index {index}"));
            }
            let ctime_secs = read_u32(data, pos)?;
            let ctime_nsecs = read_u32(data, pos + 4)?;
            let mtime_secs = read_u32(data, pos + 8)?;
            let mtime_nsecs = read_u32(data, pos + 12)?;
            let dev = read_u32(data, pos + 16)?;
            let ino = read_u32(data, pos + 20)?;
            let mode = read_u32(data, pos + 24)?;
            let uid = read_u32(data, pos + 28)?;
            let gid = read_u32(data, pos + 32)?;
            let size = read_u32(data, pos + 36)?;
            let mut oid = [0u8; HASH_LEN];
            oid.copy_from_slice(&data[pos + 40..pos + 60]);
            let flags = u16::from_be_bytes([data[pos + 60], data[pos + 61]]);
            pos += ENTRY_FIXED_LEN;

            let mut intent_to_add = false;
            let mut skip_worktree = false;
            if flags & 0x4000 != 0 {
                if data.len() < pos + 2 {
                    return Err(format!("could not parse entry at index {index}"));
                }
                let extended = u16::from_be_bytes([data[pos], data[pos + 1]]);
                pos += 2;
                intent_to_add = extended & (1 << 13) != 0;
                skip_worktree = extended & (1 << 14) != 0;
            }

            let path_start = path_backing.len();
            if has_delta_paths {
                let (strip_len, consumed) = var_int(&data[pos..])
                    .ok_or_else(|| format!("could not parse entry at index {index}"))?;
                pos += consumed;
                let nul = data[pos..]
                    .iter()
                    .position(|&b| b == 0)
                    .ok_or_else(|| format!("could not parse entry at index {index}"))?;
                let suffix = &data[pos..pos + nul];
                pos += nul + 1;

                delta_buf.clear();
                if let Some(prev) = &last_path {
                    let prev_len = prev.end - prev.start;
                    let strip_len = usize::try_from(strip_len)
                        .ok()
                        .filter(|&strip| strip <= prev_len)
                        .ok_or_else(|| format!("invalid path prefix strip at entry {index}"))?;
                    delta_buf.extend_from_slice(
                        &path_backing[prev.start..prev.start + prev_len - strip_len],
                    );
                }
                delta_buf.extend_from_slice(suffix);
                path_backing.extend_from_slice(&delta_buf);
            } else {
                let name_len = (flags & 0x0fff) as usize;
                if name_len == 0x0fff {
                    let nul = data[pos..]
                        .iter()
                        .position(|&b| b == 0)
                        .ok_or_else(|| format!("could not parse entry at index {index}"))?;
                    path_backing.extend_from_slice(&data[pos..pos + nul]);
                    pos += nul + 1;
                } else {
                    if data.len() < pos + name_len {
                        return Err(format!("could not parse entry at index {index}"));
                    }
                    path_backing.extend_from_slice(&data[pos..pos + name_len]);
                    pos += name_len;
                }
                let consumed_in_entry = pos - entry_start;
                let padding = 8 - (consumed_in_entry % 8);
                if data.len() < pos + padding {
                    return Err(format!("could not parse entry at index {index}"));
                }
                pos += padding;
            }

            let path_range = path_start..path_backing.len();
            if mode == MODE_DIR {
                is_sparse = true;
            }
            entries.push(IndexEntry {
                stat: IndexStat {
                    ctime: StatTime {
                        secs: ctime_secs,
                        nsecs: ctime_nsecs,
                    },
                    mtime: StatTime {
                        secs: mtime_secs,
                        nsecs: mtime_nsecs,
                    },
                    dev,
                    ino,
                    uid,
                    gid,
                    size,
                },
                mode,
                oid,
                intent_to_add,
                skip_worktree,
                path: path_range.clone(),
            });
            last_path = Some(path_range);
        }

        if data.len() < pos + HASH_LEN {
            return Err("index trailer is truncated".into());
        }
        let extensions = &data[pos..data.len() - HASH_LEN];
        let mut rest = extensions;
        let mut tree = None;
        while rest.len() >= 8 {
            let signature = &rest[..4];
            let size = read_u32(rest, 4)? as usize;
            rest = &rest[8..];
            let Some(extension) = rest.get(..size) else {
                break;
            };
            rest = &rest[size..];
            match signature {
                b"TREE" => tree = decode_tree(extension),
                b"sdir" => {
                    if !extension.is_empty() {
                        return Err("unsupported mandatory index extension 'sdir'".into());
                    }
                    is_sparse = true;
                }
                b"link" => return Err("split index is not supported".into()),
                signature if signature[0].is_ascii_lowercase() => {
                    return Err(format!(
                        "unsupported mandatory index extension '{}'",
                        String::from_utf8_lossy(signature)
                    ));
                }
                _ => {}
            }
        }

        Ok(Self {
            entries,
            path_backing,
            timestamp,
            is_sparse,
            tree,
        })
    }

    pub(crate) fn timestamp(&self) -> IndexTimestamp {
        self.timestamp
    }

    pub(crate) fn is_sparse(&self) -> bool {
        self.is_sparse
    }

    pub(crate) fn tree(&self) -> Option<&TreeRoot> {
        self.tree.as_ref()
    }
}

fn read_u32(data: &[u8], offset: usize) -> Result<u32, String> {
    let bytes = data
        .get(offset..offset + 4)
        .ok_or_else(|| "unexpected end of index".to_string())?;
    let bytes: [u8; 4] = bytes
        .try_into()
        .map_err(|_| "unexpected end of index".to_string())?;
    Ok(u32::from_be_bytes(bytes))
}

fn var_int(data: &[u8]) -> Option<(u64, usize)> {
    let mut index = 0usize;
    let mut byte = *data.get(index)?;
    index += 1;
    let mut value = u64::from(byte) & 0x7f;
    while byte & 0x80 != 0 {
        byte = *data.get(index)?;
        index += 1;
        value += 1;
        value = (value << 7) + (u64::from(byte) & 0x7f);
    }
    Some((value, index))
}

fn decode_tree(data: &[u8]) -> Option<TreeRoot> {
    let (node, rest) = decode_tree_node(data)?;
    if !rest.is_empty() {
        return None;
    }
    let (name, oid, num_entries) = node;
    Some(TreeRoot {
        name: name.to_vec(),
        oid,
        num_entries,
    })
}

type DecodedNode<'a> = (&'a [u8], [u8; HASH_LEN], Option<u32>);

fn decode_tree_node(data: &[u8]) -> Option<(DecodedNode<'_>, &[u8])> {
    let (name, rest) = split_at_byte(data, 0)?;
    let (count_str, rest) = split_at_byte(rest, b' ')?;
    let count: i64 = std::str::from_utf8(count_str).ok()?.parse().ok()?;
    let (subtrees_str, rest) = split_at_byte(rest, b'\n')?;
    let subtree_count: usize = std::str::from_utf8(subtrees_str).ok()?.parse().ok()?;

    let (oid, mut rest) = if count >= 0 {
        let (hash, rest) = rest.split_at_checked(HASH_LEN)?;
        (hash.try_into().ok()?, rest)
    } else {
        ([0u8; HASH_LEN], rest)
    };

    let mut names: Vec<&[u8]> = Vec::with_capacity(subtree_count);
    for _ in 0..subtree_count {
        let ((child_name, _, _), next) = decode_tree_node(rest)?;
        names.push(child_name);
        rest = next;
    }
    names.sort_unstable();
    if names.windows(2).any(|pair| pair[0] == pair[1]) {
        return None;
    }

    Some(((name, oid, u32::try_from(count).ok()), rest))
}

fn split_at_byte(data: &[u8], byte: u8) -> Option<(&[u8], &[u8])> {
    let index = data.iter().position(|&b| b == byte)?;
    Some((&data[..index], &data[index + 1..]))
}
