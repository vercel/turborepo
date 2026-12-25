# turborepo-ghostty

Ghostty-backed virtual terminal support for Turborepo's TUI.

This crate depends on [`libghostty-vt`](https://docs.rs/libghostty-vt) for
safe Rust bindings to [libghostty-vt](https://ghostty.org), and adds
Turborepo-specific integration:

- **`Parser`** — high-level API for task output parsing, scrolling, and selection
- **`TerminalWidget`** — ratatui widget for rendering terminal state

## Build requirements

From the repository root, set `GHOSTTY_DIR` before running Cargo:

```sh
export GHOSTTY_DIR="$(node scripts/setup-ghostty.mjs)"
```

The script caches libghostty-vt 1.1.0 under `target/ghostty` after checking the
archive's SHA-256. It uses [Ghostty releases](https://lib.ghostty.org/vt/installing.html)
on macOS and Windows and [ghostty-vt-rs prebuilds](https://github.com/nklmilojevic/ghostty-vt-rs/releases/tag/ghostty-58deb5fb9250)
on Linux. It requires `curl` and `tar` (`unzip` on macOS).

The Linux GNU archives require glibc 2.36 or later for `arc4random_buf`.
This requirement does not apply to the musl release binaries.

The default target is the Rust host. For cross-compilation, pass the Rust target
triple to the script and use the same target for Cargo. For offline builds, set
`GHOSTTY_DIR` to an existing installation with `lib` and `include` directories.

## Attribution

- **[Ghostty](https://github.com/ghostty-org/ghostty)** — terminal emulation via
  `libghostty-vt`. License: MIT.
- **[libghostty-rs](https://github.com/Uzaaft/libghostty-rs)** — Rust bindings
  (`libghostty-vt`, `libghostty-vt-sys`). License: MIT OR Apache-2.0.
- **[ratatui-ghostty](https://codeberg.org/jint/ratatui-ghostty)** — `widget.rs`
  and `convert.rs` are adapted from its ratatui integration. License: MIT.
