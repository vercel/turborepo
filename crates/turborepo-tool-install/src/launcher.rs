//! The launcher an environment's `bin` holds for a Windows `.exe` that must
//! run from its tool's tree.

/// The program `build.rs` compiles from `windows/launcher.rs`. Only Windows
/// has one.
#[cfg(windows)]
pub(crate) const PROGRAM: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/launcher.exe"));
#[cfg(not(windows))]
pub(crate) const PROGRAM: &[u8] = &[];

/// A launcher that starts the file at the absolute path `target`: the
/// program, then the trailer it reads from the end of its own file.
#[cfg(windows)]
pub(crate) fn windows_launcher(target: &str) -> Vec<u8> {
    let mut bytes = PROGRAM.to_vec();
    bytes.extend(target.as_bytes());
    bytes.extend((target.len() as u32).to_le_bytes());
    bytes.extend(b"turbo-launcher\0");
    bytes
}
