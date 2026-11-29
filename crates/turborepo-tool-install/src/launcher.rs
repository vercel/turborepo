//! The launcher an environment's `bin` holds for a Windows `.exe` that must
//! run from its tool's tree.

/// The program `build.rs` compiles from `windows/launcher.rs` for Windows.
#[cfg(windows)]
pub(crate) const PROGRAM: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/launcher.exe"));
#[cfg(not(windows))]
pub(crate) const PROGRAM: &[u8] = &[];

/// A launcher is the program, then the trailer that names its target. The
/// program reads the trailer from the end of its own file.
#[path = "../windows/trailer.rs"]
pub(crate) mod trailer;

#[cfg(test)]
#[test]
fn a_trailer_parses_to_the_program_and_the_target_it_was_made_for() {
    let (program, target) = (b"program".as_slice(), "C:\\st\u{f6}re\\a tool.exe");
    let file = [program, &trailer::encode(target)].concat();
    assert_eq!(trailer::parse(&file), Some((program, target)));
    let empty = [program, &trailer::encode("")].concat();
    assert_eq!(
        (trailer::parse(program), trailer::parse(&empty)),
        (None, None)
    );
}
