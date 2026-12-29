//! The trailer after a launcher program, which names the launcher's target:
//! the target's absolute path as UTF-8, that path's length as a
//! little-endian `u32`, then [`MAGIC`]. The launcher program and the crate
//! that writes launchers both include this file, and each uses half of it.
#![allow(dead_code)]

const MAGIC: &[u8] = b"turbo-launcher\0";

/// The trailer that names `target`.
pub(crate) fn encode(target: &str) -> Vec<u8> {
    let size = (target.len() as u32).to_le_bytes();
    [target.as_bytes(), &size, MAGIC].concat()
}

/// A launcher file's program, and the target that its trailer names.
pub(crate) fn parse(file: &[u8]) -> Option<(&[u8], &str)> {
    let (rest, size) = file.strip_suffix(MAGIC)?.split_last_chunk::<4>()?;
    let start = rest.len().checked_sub(u32::from_le_bytes(*size) as usize)?;
    let (program, target) = rest.split_at(start);
    let target = str::from_utf8(target).ok()?;
    (!target.is_empty() && !target.contains('\0')).then_some((program, target))
}
