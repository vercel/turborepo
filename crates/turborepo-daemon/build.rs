#![allow(clippy::disallowed_methods)]

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // The inputs of this script. `compile_protos` prints the same lines when it
    // succeeds; naming them here declares them on every path, and to tools
    // that read the script without running it.
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=src/proto");

    let tonic_build_result = tonic_prost_build::configure()
        .build_server(true)
        .file_descriptor_set_path("src/file_descriptor_set.bin")
        .compile_protos(&["./src/proto/turbod.proto"], &["./src/proto"]);

    let invocation = std::env::var("RUSTC_WRAPPER").unwrap_or_default();
    if invocation.ends_with("rust-analyzer") {
        if tonic_build_result.is_err() {
            println!("cargo:warning=tonic_build failed, but continuing with rust-analyzer");
        }

        return Ok(());
    }

    tonic_build_result?;

    Ok(())
}
