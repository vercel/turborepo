//! Pure-Rust virtual terminal support for Turborepo's TUI.
//!
//! This crate provides a [`Parser`] for task output and a ratatui
//! [`TerminalWidget`].

mod convert;
mod parser;
mod terminal;
mod widget;

pub use parser::Parser;
pub use terminal::{Scrollbar, Terminal};
pub use widget::{CursorState, CursorStyle, RenderState, TerminalWidget};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid terminal value")]
    InvalidValue,
}

pub type Result<T> = std::result::Result<T, Error>;

// libghostty-vt.a used to supply this weak compiler-rt helper. Without it,
// mimalloc's static C object fails to link for the static musl target once
// libghostty-vt is gone. The nibble table avoids lowering to the popcount
// intrinsic, which would recurse on targets without a hardware popcount.
const POPCOUNT_TABLE: [u8; 256] = {
    let mut table = [0u8; 256];
    let mut value = 0usize;
    while value < 256 {
        let mut bits = value as u8;
        let mut count = 0u8;
        while bits != 0 {
            bits &= bits - 1;
            count += 1;
        }
        table[value] = count;
        value += 1;
    }
    table
};

#[unsafe(no_mangle)]
pub extern "C" fn __popcountdi2(value: u64) -> i32 {
    let bytes = value.to_ne_bytes();
    let mut count = 0i32;
    let mut index = 0usize;
    while index < bytes.len() {
        count += i32::from(POPCOUNT_TABLE[bytes[index] as usize]);
        index += 1;
    }
    count
}
