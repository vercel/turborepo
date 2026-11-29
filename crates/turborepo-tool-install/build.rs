//! Compiles the programs in `windows` with the `rustc` that compiles this
//! crate. Only Windows has them: the launcher that `src/launcher.rs` embeds,
//! and the probe its tests install.

use std::{env, error::Error, path::PathBuf, process::Command};

fn main() -> Result<(), Box<dyn Error>> {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=windows");
    if env::var_os("CARGO_CFG_WINDOWS").is_some() {
        compile("launcher")?;
        compile("probe")?;
    }
    Ok(())
}

/// `windows/<program>.rs` as `<program>.exe` in `OUT_DIR`.
fn compile(program: &str) -> Result<(), Box<dyn Error>> {
    let mut rustc = Command::new(env::var("RUSTC")?);
    rustc
        .current_dir("windows")
        .arg(format!("{program}.rs"))
        .args(["--edition=2024", "--crate-type=bin"])
        .args(["-Copt-level=s", "-Cpanic=abort"])
        // The launcher's bytes are part of an environment's key, so one
        // toolchain must always build the same bytes. By default the MSVC
        // linker stamps the build time into them and writes a debug file.
        .args(["-Clink-arg=/DEBUG:NONE", "-Clink-arg=/Brepro"])
        // A clean Windows machine has no C runtime DLL.
        .arg("-Ctarget-feature=+crt-static")
        .arg(format!("--target={}", env::var("TARGET")?))
        .arg("-o")
        .arg(PathBuf::from(env::var("OUT_DIR")?).join(format!("{program}.exe")));
    if let Ok(linker) = env::var("RUSTC_LINKER") {
        rustc.arg(format!("-Clinker={linker}"));
    }
    if !rustc.status()?.success() {
        return Err(format!("cannot compile windows/{program}.rs").into());
    }
    Ok(())
}
