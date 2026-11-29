//! The launcher an environment's `bin` holds for a Windows `.exe` that must
//! run from its tool's tree.

/// The program `build.rs` compiles from `windows/launcher.rs`. Only Windows
/// has one.
#[cfg(windows)]
pub(crate) const PROGRAM: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/launcher.exe"));
#[cfg(not(windows))]
pub(crate) const PROGRAM: &[u8] = &[];

/// The trailer that names the absolute path `target`. A launcher is the
/// program, then the trailer, which it reads from the end of its own file.
pub(crate) fn trailer(target: &str) -> Vec<u8> {
    let mut bytes = Vec::new();
    bytes.extend(target.as_bytes());
    bytes.extend((target.len() as u32).to_le_bytes());
    bytes.extend(b"turbo-launcher\0");
    bytes
}
