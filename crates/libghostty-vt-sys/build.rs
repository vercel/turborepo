use std::{
    env,
    path::{Path, PathBuf},
    process::Command,
};

/// Pinned ghostty commit. Update this to pull a newer version.
const GHOSTTY_REPO: &str = "https://github.com/ghostty-org/ghostty.git";
const GHOSTTY_COMMIT: &str = "5147c0a503cdeed7615cce245cdd815ed7a6b692";

#[derive(Clone, Copy)]
enum LinkMode {
    Dynamic,
    Static,
}

impl LinkMode {
    fn current() -> Self {
        if cfg!(feature = "link-dynamic") {
            Self::Dynamic
        } else {
            Self::Static
        }
    }

    fn artifact_kind(self) -> &'static str {
        match self {
            Self::Dynamic => "shared library",
            Self::Static => "static library",
        }
    }

    fn matches_library(self, target: &str, file_name: &str) -> bool {
        match self {
            Self::Dynamic => {
                if target.contains("darwin") {
                    file_name.starts_with("libghostty-vt") && file_name.ends_with(".dylib")
                } else if target.contains("windows") {
                    file_name == "ghostty-vt.lib"
                        || file_name == "ghostty-vt.dll"
                        || file_name == "libghostty-vt.dll.lib"
                        || file_name == "libghostty-vt.dll.a"
                } else {
                    file_name == "libghostty-vt.so" || file_name.starts_with("libghostty-vt.so.")
                }
            }
            Self::Static => {
                if target.contains("windows") {
                    file_name == "ghostty-vt-static.lib"
                } else {
                    file_name == "libghostty-vt.a"
                }
            }
        }
    }

    #[cfg(feature = "pkg-config")]
    fn pkg_config_name(self) -> &'static str {
        match self {
            Self::Dynamic => "libghostty-vt",
            Self::Static => "libghostty-vt-static",
        }
    }
}

fn main() {
    // docs.rs has no Zig toolchain. The checked-in bindings in src/bindings.rs
    // are enough for generating documentation, so skip the entire native
    // build when running under docs.rs.
    if env::var("DOCS_RS").is_ok() {
        return;
    }

    let link_mode = LinkMode::current();

    println!("cargo:rerun-if-env-changed=LIBGHOSTTY_VT_SYS_OPTIMIZE");
    println!("cargo:rerun-if-env-changed=GHOSTTY_SOURCE_DIR");
    println!("cargo:rerun-if-env-changed=GHOSTTY_ZIG_SYSTEM_DIR");
    println!("cargo:rerun-if-env-changed=TARGET");
    println!("cargo:rerun-if-env-changed=HOST");
    println!("cargo:rerun-if-env-changed=DEBUG");
    println!("cargo:rerun-if-env-changed=OPT_LEVEL");
    println!("cargo:rerun-if-env-changed=MACOSX_DEPLOYMENT_TARGET");
    println!("cargo:rerun-if-changed=build.rs");

    // An explicit source override should stay authoritative even when the
    // pkg-config feature is enabled, so local Ghostty checkouts remain easy to
    // test against.
    if env::var_os("GHOSTTY_SOURCE_DIR").is_some() {
        build_vendored(link_mode);
        return;
    }

    // When the pkg-config feature is enabled, prefer an installed library over
    // fetching Ghostty. libghostty is pre-1.0, so this crate intentionally does
    // not promise compatibility with every installed C API revision.
    #[cfg(feature = "pkg-config")]
    if try_pkg_config(link_mode) {
        return;
    }

    build_vendored(link_mode);
}

/// Build libghostty-vt from source via zig. The zig build itself generates
/// shared and static artifacts plus pkg-config files in `share/pkgconfig/`.
fn build_vendored(link_mode: LinkMode) {
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR must be set"));
    let target = env::var("TARGET").expect("TARGET must be set");
    let host = env::var("HOST").expect("HOST must be set");

    // Locate ghostty source: env override > fetch into OUT_DIR.
    let ghostty_dir = match env::var("GHOSTTY_SOURCE_DIR") {
        Ok(dir) => {
            let p = PathBuf::from(dir);
            assert!(
                p.join("build.zig").exists(),
                "GHOSTTY_SOURCE_DIR does not contain build.zig: {}",
                p.display()
            );
            p
        }
        Err(_) => {
            let dir = fetch_ghostty(&out_dir);
            if target.contains("apple-darwin") {
                let deployment_target = env::var("MACOSX_DEPLOYMENT_TARGET")
                    .expect("MACOSX_DEPLOYMENT_TARGET must be set for macOS builds");
                set_ghostty_macos_deployment_target(&dir, &deployment_target);
                localize_libsystem_symbols_in_every_archive_member(&dir);
            }
            dir
        }
    };

    // Build libghostty-vt via zig.
    let install_prefix = out_dir.join("ghostty-install");
    let zig_cache_dir = out_dir.join("zig-cache");
    let zig_global_cache_dir = out_dir.join("zig-global-cache");

    let optimize = zig_optimize_mode();

    let mut build = Command::new("zig");
    build
        .arg("build")
        .arg("-Demit-lib-vt=true")
        .arg(format!("-Doptimize={optimize}"))
        // Cargo artifacts can run on a different machine than the one that
        // built them. Without an explicit CPU, Zig uses the build host's
        // native features and can emit instructions unsupported by older
        // machines (for example, AVX2 on pre-Haswell x86_64 CPUs).
        .arg("-Dcpu=baseline")
        .arg("-Demit-xcframework=false")
        .arg("-Dapp-runtime=none")
        .arg("--prefix")
        .arg(&install_prefix)
        .arg("--cache-dir")
        .arg(&zig_cache_dir)
        .current_dir(&ghostty_dir);

    // Package managers can provide Ghostty's Zig package cache ahead of time
    // and ask Zig to resolve packages from that immutable store path instead
    // of fetching during this Cargo build script.
    if let Ok(dir) = env::var("GHOSTTY_ZIG_SYSTEM_DIR") {
        assert!(
            !dir.is_empty(),
            "GHOSTTY_ZIG_SYSTEM_DIR must not be empty when set"
        );
        let zig_system_dir = PathBuf::from(dir);
        assert!(
            zig_system_dir.exists(),
            "GHOSTTY_ZIG_SYSTEM_DIR does not exist: {}",
            zig_system_dir.display()
        );
        build
            .arg("--system")
            .arg(&zig_system_dir)
            .env("ZIG_GLOBAL_CACHE_DIR", &zig_global_cache_dir);
    }

    // Always pass an explicit macOS target so Zig uses the same deployment
    // target as rustc and native dependencies built through cc-rs. Otherwise,
    // Zig derives its minimum from the host and produces objects that cannot be
    // linked cleanly into binaries targeting older macOS releases.
    if target.contains("apple-darwin") {
        let deployment_target = env::var("MACOSX_DEPLOYMENT_TARGET")
            .expect("MACOSX_DEPLOYMENT_TARGET must be set for macOS builds");
        let architecture = target
            .strip_suffix("-apple-darwin")
            .expect("macOS target must end in -apple-darwin");
        build.arg(format!(
            "-Dtarget={architecture}-macos.{deployment_target}-none"
        ));
    } else if target.contains("windows") || target != host {
        // Rust's HOST describes rustc, which may differ from the Zig compiler
        // architecture when Windows runs a compiler under emulation.
        build.arg(format!("-Dtarget={}", zig_target(&target)));
    }

    run(build, "zig build");

    if target.contains("apple-darwin") && matches!(link_mode, LinkMode::Static) {
        let archive = install_prefix.join("lib/libghostty-vt.a");
        // Source overrides must remain untouched. Localize the build-owned
        // output too, so an upstream checkout gets the same protection.
        localize_libsystem_symbols_in_archive(&archive);
        assert_libsystem_symbols_not_overridden(&archive);
    }

    let lib_dir = install_prefix.join("lib");
    let include_dir = install_prefix.join("include");
    let search_dirs = library_search_dirs(&target, &install_prefix);
    warn_unused_xcframework(&lib_dir);

    let has_requested_library = search_dirs.iter().any(|dir| {
        std::fs::read_dir(dir)
            .unwrap_or_else(|error| panic!("failed to read {}: {error}", dir.display()))
            .any(|entry| {
                let entry = entry.unwrap_or_else(|error| {
                    panic!("failed to read entry from {}: {error}", dir.display())
                });
                let file_name = entry.file_name();
                let Some(file_name) = file_name.to_str() else {
                    return false;
                };

                link_mode.matches_library(&target, file_name)
            })
    });
    assert!(
        has_requested_library,
        "expected libghostty-vt {} in one of {:?}",
        link_mode.artifact_kind(),
        search_dirs
    );
    assert!(
        include_dir.join("ghostty").join("vt.h").exists(),
        "expected header at {}",
        include_dir.join("ghostty").join("vt.h").display()
    );

    println!(
        "cargo:rustc-env=LIBGHOSTTY_VT_SYS_INCLUDE_DIR={}",
        include_dir.display()
    );
    for dir in &search_dirs {
        println!("cargo:rustc-link-search=native={}", dir.display());
    }
    match link_mode {
        LinkMode::Dynamic => println!("cargo:rustc-link-lib=dylib=ghostty-vt"),
        LinkMode::Static => {
            // MSVC resolves `static=ghostty-vt` to `ghostty-vt.lib`, which is the DLL
            // import library. Link the actual static archive so release binaries do
            // not depend on `ghostty-vt.dll` at runtime.
            if target.contains("windows") && target.contains("msvc") {
                println!("cargo:rustc-link-lib=static=ghostty-vt-static");
            } else {
                println!("cargo:rustc-link-lib=static=ghostty-vt");
            }
        }
    }
    emit_include_metadata(&[include_dir]);
}

fn warn_unused_xcframework(lib_dir: &Path) {
    let xcframework = lib_dir.join("ghostty-vt.xcframework");
    if xcframework.exists() {
        println!(
            "cargo:warning=unused libghostty-vt XCFramework emitted at {}; Cargo links the dylib \
             or archive directly",
            xcframework.display()
        );
    }
}

#[cfg(feature = "pkg-config")]
fn try_pkg_config(link_mode: LinkMode) -> bool {
    let mut config = pkg_config::Config::new();
    let lib = match link_mode {
        LinkMode::Dynamic => config.probe(link_mode.pkg_config_name()),
        LinkMode::Static => config
            .statik(true)
            .cargo_metadata(false)
            .probe(link_mode.pkg_config_name()),
    };
    let lib = match lib {
        Ok(lib) => lib,
        Err(_) => return false,
    };

    if let LinkMode::Static = link_mode {
        emit_static_pkg_config_metadata(&lib);
    }
    emit_include_metadata(&lib.include_paths);
    true
}

#[cfg(feature = "pkg-config")]
fn emit_static_pkg_config_metadata(lib: &pkg_config::Library) {
    for path in &lib.link_paths {
        println!("cargo:rustc-link-search=native={}", path.display());
    }
    for path in &lib.link_files {
        if let Some(parent) = path.parent() {
            println!("cargo:rustc-link-search=native={}", parent.display());
        }
    }
    for path in &lib.framework_paths {
        println!("cargo:rustc-link-search=framework={}", path.display());
    }
    for framework in &lib.frameworks {
        println!("cargo:rustc-link-lib=framework={framework}");
    }

    println!("cargo:rustc-link-lib=static=ghostty-vt");
    for library in &lib.libs {
        if library != "ghostty-vt" {
            println!("cargo:rustc-link-lib={library}");
        }
    }
    for args in &lib.ld_args {
        if !args.is_empty() {
            println!("cargo:rustc-link-arg=-Wl,{}", args.join(","));
        }
    }
}

fn emit_include_metadata(include_paths: &[PathBuf]) {
    if include_paths.is_empty() {
        return;
    }

    let joined = env::join_paths(include_paths)
        .unwrap_or_else(|error| panic!("failed to join include paths for cargo metadata: {error}"));
    println!("cargo:include={}", joined.to_string_lossy());
}

/// Decide which Zig 0.17 optimization mode to pass to `zig build`.
///
/// `LIBGHOSTTY_VT_SYS_OPTIMIZE` accepts `debug`, `safe`, `fast`, and `small`.
/// The pre-0.17 names remain accepted for compatibility with existing builds.
/// Defaults to `fast`, or `debug` when Cargo enables debug information.
fn zig_optimize_mode() -> &'static str {
    if let Ok(override_mode) = env::var("LIBGHOSTTY_VT_SYS_OPTIMIZE") {
        return match override_mode.as_str() {
            "Debug" | "debug" => "debug",
            "ReleaseSafe" | "safe" => "safe",
            "ReleaseFast" | "fast" => "fast",
            "ReleaseSmall" | "small" => "small",
            other => panic!(
                "LIBGHOSTTY_VT_SYS_OPTIMIZE must be debug, safe, fast, or small (legacy \
                 Debug/Release* names are also accepted; got '{other}')"
            ),
        };
    }

    if env::var("DEBUG").as_deref() == Ok("true") {
        return "debug";
    }

    match env::var("OPT_LEVEL").as_deref() {
        Ok("s") | Ok("z") => "small",
        _ => "fast",
    }
}

/// Clone ghostty at the pinned commit into OUT_DIR/ghostty-src.
/// Reuses an existing clone if the commit matches.
fn fetch_ghostty(out_dir: &Path) -> PathBuf {
    let src_dir = out_dir.join("ghostty-src");
    let stamp = src_dir.join(".ghostty-commit");

    // Skip fetch if we already have the right commit.
    if stamp.exists()
        && let Ok(existing) = std::fs::read_to_string(&stamp)
        && existing.trim() == GHOSTTY_COMMIT
    {
        return src_dir;
    }

    // Clean and clone fresh.
    if src_dir.exists() {
        std::fs::remove_dir_all(&src_dir)
            .unwrap_or_else(|e| panic!("failed to remove {}: {e}", src_dir.display()));
    }

    eprintln!("Fetching ghostty {GHOSTTY_COMMIT} ...");

    let mut clone = Command::new("git");
    clone
        .arg("clone")
        .arg("--filter=blob:none")
        .arg("--no-checkout")
        .arg(GHOSTTY_REPO)
        .arg(&src_dir);
    run(clone, "git clone ghostty");

    let mut checkout = Command::new("git");
    checkout
        .arg("checkout")
        .arg(GHOSTTY_COMMIT)
        .current_dir(&src_dir);
    run(checkout, "git checkout ghostty commit");

    std::fs::write(&stamp, GHOSTTY_COMMIT).unwrap_or_else(|e| panic!("failed to write stamp: {e}"));

    src_dir
}

fn set_ghostty_macos_deployment_target(ghostty_dir: &Path, deployment_target: &str) {
    let major = deployment_target
        .split('.')
        .next()
        .expect("macOS deployment target must contain a major version");
    assert!(
        major.parse::<u16>().is_ok(),
        "invalid MACOSX_DEPLOYMENT_TARGET: {deployment_target}"
    );

    let config_path = ghostty_dir.join("src/build/Config.zig");
    let source = std::fs::read_to_string(&config_path)
        .unwrap_or_else(|error| panic!("failed to read {}: {error}", config_path.display()));
    let old = "            .major = 13,";
    let new = format!("            .major = {major},");

    if source.contains(&new) {
        return;
    }
    assert!(
        source.contains(old),
        "expected Ghostty macOS deployment target in {}",
        config_path.display()
    );

    std::fs::write(&config_path, source.replacen(old, &new, 1))
        .unwrap_or_else(|error| panic!("failed to write {}: {error}", config_path.display()));
}

/// Libc symbols that the static library must leave to libSystem. If the
/// archive defines them globally, the linker binds every caller in the final
/// executable to them, replacing libSystem's `memset` and friends for the whole
/// process. Ghostty's own `libsystem_override.sh` removes these definitions.
const LIBSYSTEM_SYMBOLS: [&str; 6] = [
    "_bcmp", "_memcmp", "_memcpy", "_memmove", "_memset", "_strlen",
];

/// Marker line in `libsystem_override.sh` at which the archive rewrite starts.
const LIBSYSTEM_OVERRIDE_REWRITE_START: &str = "xcrun ar x \"$out\" compiler_rt.o";

/// The archive rewrite, applied to every member instead of only
/// `compiler_rt.o`.
const LIBSYSTEM_OVERRIDE_REWRITE_ALL_MEMBERS: &str = r#"xcrun ar x "$out"
sort -u localize.txt >loc.txt
for member in *.o; do
  chmod 644 "$member"
  xcrun nm -g "$member" | awk '$2 ~ /^[A-TV-Z]$/ {print $3}' | sort -u >all.txt
  if comm -12 all.txt loc.txt | grep -q .; then
    comm -23 all.txt loc.txt >keep.txt
    xcrun nmedit -s keep.txt "$member"
  fi
done
xcrun ar r "$out" *.o
xcrun ranlib "$out" 2>/dev/null || true
"#;

/// Ghostty's `libsystem_override.sh` localises the libc symbols that Zig
/// defines only in the `compiler_rt.o` archive member. Zig 0.16 also defines
/// `memset` in the library's main object, where the script leaves it global, so
/// the executable ends up using Zig's `memset` instead of libSystem's. Rewrite
/// the script to localise them in every member.
fn localize_libsystem_symbols_in_every_archive_member(ghostty_dir: &Path) {
    let script_path = ghostty_dir.join("src/build/libsystem_override.sh");
    let source = std::fs::read_to_string(&script_path)
        .unwrap_or_else(|error| panic!("failed to read {}: {error}", script_path.display()));

    if source.contains(LIBSYSTEM_OVERRIDE_REWRITE_ALL_MEMBERS) {
        return;
    }
    let start = source
        .find(LIBSYSTEM_OVERRIDE_REWRITE_START)
        .unwrap_or_else(|| {
            panic!(
                "expected the compiler_rt.o archive rewrite in {}",
                script_path.display()
            )
        });

    let rewritten = format!(
        "{}{LIBSYSTEM_OVERRIDE_REWRITE_ALL_MEMBERS}",
        &source[..start]
    );
    std::fs::write(&script_path, rewritten)
        .unwrap_or_else(|error| panic!("failed to write {}: {error}", script_path.display()));
}

/// Localize guarded libc symbols in the installed archive without modifying
/// the source checkout, including when GHOSTTY_SOURCE_DIR is set.
fn localize_libsystem_symbols_in_archive(archive: &Path) {
    let parent = archive
        .parent()
        .unwrap_or_else(|| panic!("archive has no parent: {}", archive.display()));
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let work_dir = parent.join(format!("libsystem-localize-{}-{nonce}", std::process::id()));
    std::fs::create_dir(&work_dir)
        .unwrap_or_else(|error| panic!("failed to create {}: {error}", work_dir.display()));
    std::fs::write(work_dir.join("localize.txt"), LIBSYSTEM_SYMBOLS.join("\n"))
        .unwrap_or_else(|error| panic!("failed to write localization symbols: {error}"));

    let mut localize = Command::new("/bin/sh");
    localize
        .arg("-c")
        .arg(format!(
            "set -eu\nout=\"$1\"\n{LIBSYSTEM_OVERRIDE_REWRITE_ALL_MEMBERS}"
        ))
        .arg("libsystem-localize")
        .arg(archive)
        .current_dir(&work_dir);
    run(localize, "localize libSystem symbols in installed archive");
    std::fs::remove_dir_all(&work_dir)
        .unwrap_or_else(|error| panic!("failed to remove {}: {error}", work_dir.display()));
}

/// Fails the build if the static library still defines libSystem's symbols
/// globally.
fn assert_libsystem_symbols_not_overridden(archive: &Path) {
    let output = Command::new("nm")
        .arg("-gU")
        .arg(archive)
        .output()
        .unwrap_or_else(|error| panic!("failed to execute nm on {}: {error}", archive.display()));
    assert!(
        output.status.success(),
        "nm failed on {}: {}",
        archive.display(),
        String::from_utf8_lossy(&output.stderr)
    );

    let listing = String::from_utf8_lossy(&output.stdout);
    let overridden = listing
        .lines()
        .filter_map(|line| line.split_whitespace().last())
        .filter(|symbol| LIBSYSTEM_SYMBOLS.contains(symbol))
        .collect::<Vec<_>>();
    assert!(
        overridden.is_empty(),
        "{} exports {overridden:?}, which would replace libSystem's implementations in the final \
         executable",
        archive.display()
    );
}

fn run(mut command: Command, context: &str) {
    let status = command
        .status()
        .unwrap_or_else(|error| panic!("failed to execute {context}: {error}"));
    assert!(status.success(), "{context} failed with status {status}");
}

/// Returns directories to search for the built library artifact.
/// On Windows, Zig may place the DLL in `bin/` and the import lib in `lib/`,
/// so both are included.
fn library_search_dirs(target: &str, install_prefix: &Path) -> Vec<PathBuf> {
    let mut dirs = vec![install_prefix.join("lib")];
    if target.contains("windows") {
        dirs.push(install_prefix.join("bin"));
    }
    dirs
}

fn zig_target(target: &str) -> String {
    let value = match target {
        "x86_64-unknown-linux-gnu" => "x86_64-linux-gnu",
        "x86_64-unknown-linux-musl" => "x86_64-linux-musl",
        "aarch64-unknown-linux-gnu" => "aarch64-linux-gnu",
        "aarch64-unknown-linux-musl" => "aarch64-linux-musl",
        "x86_64-pc-windows-gnu" => "x86_64-windows-gnu",
        "x86_64-pc-windows-gnullvm" => "x86_64-windows-gnu",
        "aarch64-pc-windows-gnullvm" => "aarch64-windows-gnu",
        "x86_64-pc-windows-msvc" => "x86_64-windows-msvc",
        "aarch64-pc-windows-msvc" => "aarch64-windows-msvc",
        "aarch64-linux-android" => "aarch64-linux-android",
        "x86_64-linux-android" => "x86_64-linux-android",
        other => panic!("unsupported Rust target for vendored build: {other}"),
    };
    value.to_owned()
}
