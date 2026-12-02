fn main() {
    // Nothing below reads a file. Without a declared input, cargo reruns this
    // script whenever any file in the package changes.
    println!("cargo:rerun-if-changed=build.rs");
    #[cfg(target_os = "linux")]
    {
        println!("cargo:rustc-cfg=feature=\"manual_recursive_watch\"");
        println!("cargo:rustc-cfg=feature=\"watch_ancestors\"");
    }
    #[cfg(target_os = "windows")]
    {
        println!("cargo:rustc-cfg=feature=\"watch_ancestors\"");
    }
}
