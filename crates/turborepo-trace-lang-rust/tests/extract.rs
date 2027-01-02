#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::Path;

use turborepo_trace_core::{Base, ExtractCx, Fact, Language, PathInterner, RefSink, TraceOptions};
use turborepo_trace_lang_rust::RustLanguage;

fn options_for(target: &str, all_targets: bool) -> TraceOptions {
    TraceOptions {
        target: Some(target.into()),
        all_targets,
        ..Default::default()
    }
}

fn options() -> TraceOptions {
    options_for("x86_64-unknown-linux-gnu", false)
}

fn refs_with(path: &str, src: &str, options: TraceOptions) -> Vec<String> {
    let interner = PathInterner::new();
    let p = Path::new(path);
    let cx = ExtractCx {
        file: interner.intern(p),
        path: p,
        options: &options,
    };
    let mut sink = RefSink::new();
    RustLanguage::new().extract(src.as_bytes(), &cx, &mut sink);
    for r in sink.refs() {
        assert!(r.span.end as usize <= src.len() && r.span.start <= r.span.end);
    }
    sink.refs()
        .iter()
        .map(|r| {
            let base = match &r.base {
                Base::FileDir => "file_dir".to_owned(),
                Base::Cwd => "cwd".to_owned(),
                Base::ProjectRoot => "project".to_owned(),
                Base::Dir(_) => "dir".to_owned(),
                Base::Language(l) => (*l).to_owned(),
            };
            let flags: Vec<_> = r.flags.names().collect();
            let u = r
                .uncertainty
                .as_ref()
                .map(|u| format!(" !{}", u.kind))
                .unwrap_or_default();
            format!(
                "{} {} {} [{}] {}{}",
                r.kind,
                base,
                r.spec,
                flags.join(","),
                r.phase.as_str(),
                u
            )
        })
        .collect()
}

fn refs_at(path: &str, src: &str) -> Vec<String> {
    refs_with(path, src, options())
}

fn refs_for(src: &str, target: &str, all_targets: bool) -> Vec<String> {
    refs_with("/p/src/lib.rs", src, options_for(target, all_targets))
}

fn refs(src: &str) -> Vec<String> {
    refs_at("/p/src/lib.rs", src)
}

#[test]
fn inner_doc_embed_before_cfg_item() {
    assert_eq!(
        refs(
            "#![no_std]\n#![doc = include_str!(\"../README.md\")]\n#![doc(html_logo_url = \
             \"x\")]\n\n#[cfg(not(miri))]\n#[cfg(target_arch = \"aarch64\")]\n#[doc(hidden)]\npub \
             mod aarch64;\n"
        ),
        ["embed file_dir ../README.md [] build"]
    );
}

#[test]
fn module_declarations() {
    assert_eq!(
        refs("mod a; pub mod b; pub(crate) mod r#c; mod d { fn f() {} }"),
        [
            "mod rust_mod a [] build",
            "mod rust_mod b [] build",
            "mod rust_mod c [] build",
        ]
    );
}

#[test]
fn inline_modules_and_path_attributes() {
    let src = r#"
mod outer {
    mod inner;
    #[path = "p.rs"] mod q;
    pub mod deep { mod x; }
}
#[path = "zz"]
mod t { mod u; }
#[path = "../shared/s.rs"]
mod s;
"#;
    assert_eq!(
        refs(src),
        [
            "mod rust_mod outer::inner [] build",
            "mod rust_mod_path outer::p.rs [] build",
            "mod rust_mod outer/deep::x [] build",
            "mod rust_mod zz::u [] build",
            "mod rust_mod_path ../shared/s.rs [] build",
        ]
    );
}

#[test]
fn cfg_on_modules_and_blocks() {
    let src = r#"
#[cfg(windows)] mod w;
#[cfg(unix)] mod u;
#[cfg(test)] mod tests;
#[cfg(feature = "x")] mod f;
#[cfg(all(target_os = "linux", not(target_env = "musl")))] mod gnu;
#[cfg(windows)]
mod win { mod inner; }
#[cfg(windows)]
fn g() { let _ = include_str!("w.txt"); }
#[cfg(any(unix, feature = "y"))]
fn h() { let _ = include_str!("h.txt"); }
#[derive(Debug)]
#[cfg(target_os = "macos")]
struct S { a: u8 }
mod after;
"#;
    assert_eq!(
        refs(src),
        [
            "mod rust_mod u [] build",
            "mod rust_mod tests [conditional] build",
            "mod rust_mod f [conditional] build",
            "mod rust_mod gnu [] build",
            "embed file_dir h.txt [] build",
            "mod rust_mod after [] build",
        ]
    );
    assert_eq!(
        refs_for(src, "x86_64-pc-windows-msvc", false),
        [
            "mod rust_mod w [] build",
            "mod rust_mod tests [conditional] build",
            "mod rust_mod f [conditional] build",
            "mod rust_mod win::inner [] build",
            "embed file_dir w.txt [] build",
            "embed file_dir h.txt [conditional] build",
            "mod rust_mod after [] build",
        ]
    );
    assert_eq!(
        refs_for(src, "x86_64-unknown-linux-gnu", true),
        [
            "mod rust_mod w [conditional] build",
            "mod rust_mod u [conditional] build",
            "mod rust_mod tests [conditional] build",
            "mod rust_mod f [conditional] build",
            "mod rust_mod gnu [conditional] build",
            "mod rust_mod win::inner [conditional] build",
            "embed file_dir w.txt [conditional] build",
            "embed file_dir h.txt [conditional] build",
            "mod rust_mod after [] build",
        ]
    );
}

#[test]
fn escaped_path_attributes_decode_and_undecodable_ones_stay_unknown() {
    assert_eq!(
        refs(r#"#[path = "te\u{7_3}ts.rs"] mod hidden;"#),
        ["mod rust_mod_path tests.rs [] build"]
    );
    assert_eq!(
        refs(r#"#[path = "hid\u{6_4}en.rs"] mod decoy;"#),
        ["mod rust_mod_path hidden.rs [] build"]
    );
    assert_eq!(
        refs(r#"#[path = "\u{110000}"] mod decoy;"#),
        ["mod rust_mod <unknown> [] build !parse_incomplete"]
    );
    assert_eq!(
        refs(r#"#[path = "\u{_41}"] mod decoy;"#),
        ["mod rust_mod <unknown> [] build !parse_incomplete"]
    );
}

#[test]
fn deep_true_cfg_keeps_the_module() {
    let cfg = format!("{}unix{}", "all(".repeat(20), ")".repeat(20));
    let src = format!("#[cfg({cfg})]\nmod kept;\n");
    let got = refs(&src);
    assert!(
        got.iter().any(|r| r.contains("mod rust_mod kept")),
        "{got:?}"
    );
    let leaked = format!(
        "{}all(unix, not(all(feature) windows)){}",
        "all(".repeat(31),
        ")".repeat(31)
    );
    let src = format!("#[cfg({leaked})]\nmod kept;\n");
    let got = refs(&src);
    assert!(
        got.iter()
            .any(|r| r.contains("kept") && r.contains("conditional")),
        "module disappeared: {got:?}"
    );
}

#[test]
fn bom_before_module_is_still_a_module() {
    let src = "\u{feff}mod kept;\n";
    let got = refs(src);
    assert!(
        got.iter().any(|r| r.contains("mod rust_mod kept")),
        "{got:?}"
    );
}

#[test]
fn string_binding_under_the_budget_is_kept() {
    let src = r#"
const DIR: &str = "data";
const FILE: &str = concat!(DIR, "/a.json");
fn f() { let _ = include_str!(FILE); }
"#;
    let got = refs(src);
    assert!(got.iter().any(|r| r.contains("data/a.json")), "{got:?}");
}

#[test]
fn nested_cfg_attr_keeps_the_module() {
    let mut attr = "cfg(unix)".to_string();
    for _ in 0..40 {
        attr = format!("cfg_attr(unix, {attr})");
    }
    let src = format!("#[{attr}]\nmod kept;\n");
    assert!(
        refs(&src).iter().any(|r| r.contains("mod rust_mod kept")),
        "{src}"
    );
}

#[test]
fn cfg_attr_paths() {
    let src = r#"
#[cfg_attr(unix, path = "unix.rs")] mod sys;
#[cfg_attr(windows, path = "w.rs")] mod sys2;
#[cfg_attr(feature = "x", path = "x.rs")] mod sys3;
#[cfg_attr(test, cfg(windows))] mod only_non_test_or_windows;
"#;
    assert_eq!(
        refs(src),
        [
            "mod rust_mod_path unix.rs [] build",
            "mod rust_mod sys2 [] build",
            "mod rust_mod sys3 [optional,conditional] build",
            "mod rust_mod_path x.rs [optional,conditional] build",
            "mod rust_mod only_non_test_or_windows [conditional] build",
        ]
    );
    assert_eq!(
        refs_for(src, "x86_64-pc-windows-msvc", false),
        [
            "mod rust_mod sys [] build",
            "mod rust_mod_path w.rs [] build",
            "mod rust_mod sys3 [optional,conditional] build",
            "mod rust_mod_path x.rs [optional,conditional] build",
            "mod rust_mod only_non_test_or_windows [] build",
        ]
    );
    assert_eq!(
        refs_for(src, "x86_64-unknown-linux-gnu", true),
        [
            "mod rust_mod sys [optional,conditional] build",
            "mod rust_mod_path unix.rs [optional,conditional] build",
            "mod rust_mod sys2 [optional,conditional] build",
            "mod rust_mod_path w.rs [optional,conditional] build",
            "mod rust_mod sys3 [optional,conditional] build",
            "mod rust_mod_path x.rs [optional,conditional] build",
            "mod rust_mod only_non_test_or_windows [conditional] build",
        ]
    );
}

#[test]
fn cfg_if_chains() {
    let src = r#"
cfg_if::cfg_if! {
    if #[cfg(windows)] {
        mod w;
    } else if #[cfg(unix)] {
        mod u;
    } else {
        mod other;
    }
}
cfg_if! {
    if #[cfg(libc_align)] {
        mod align;
    } else {
        mod no_align;
    }
}
cfg_if! {
    if #[cfg(target_os = "macos")] {
        mod mac;
    } else if #[cfg(feature = "x")] {
        mod x;
    } else {
        mod fallback;
    }
}
fn f() { if a { mod_like(); } else { mod after; } }
"#;
    assert_eq!(
        refs(src),
        [
            "mod rust_mod u [] build",
            "mod rust_mod align [conditional] build",
            "mod rust_mod no_align [conditional] build",
            "mod rust_mod x [conditional] build",
            "mod rust_mod fallback [conditional] build",
            "mod rust_mod after [] build",
        ]
    );
    assert_eq!(
        refs_for(src, "x86_64-pc-windows-msvc", false),
        [
            "mod rust_mod w [] build",
            "mod rust_mod align [conditional] build",
            "mod rust_mod no_align [conditional] build",
            "mod rust_mod x [conditional] build",
            "mod rust_mod fallback [conditional] build",
            "mod rust_mod after [] build",
        ]
    );
    assert_eq!(
        refs_for(src, "aarch64-apple-darwin", false),
        [
            "mod rust_mod u [] build",
            "mod rust_mod align [conditional] build",
            "mod rust_mod no_align [conditional] build",
            "mod rust_mod mac [] build",
            "mod rust_mod after [] build",
        ]
    );
    assert_eq!(
        refs_for(src, "x86_64-unknown-linux-gnu", true),
        [
            "mod rust_mod w [conditional] build",
            "mod rust_mod u [conditional] build",
            "mod rust_mod other [conditional] build",
            "mod rust_mod align [conditional] build",
            "mod rust_mod no_align [conditional] build",
            "mod rust_mod mac [conditional] build",
            "mod rust_mod x [conditional] build",
            "mod rust_mod fallback [conditional] build",
            "mod rust_mod after [] build",
        ]
    );
}

#[test]
fn inner_cfg_attribute_drops_the_file() {
    assert!(refs("#![cfg(windows)]\nmod a;\n").is_empty());
    assert_eq!(
        refs_for(
            "#![cfg(windows)]\nmod a;\n",
            "x86_64-pc-windows-msvc",
            false
        ),
        ["mod rust_mod a [] build"]
    );
    assert!(refs_for("#![cfg(unix)]\nmod a;\n", "x86_64-pc-windows-msvc", false).is_empty());
    assert_eq!(
        refs_for(
            "#![cfg(windows)]\nmod a;\n",
            "x86_64-unknown-linux-gnu",
            true
        ),
        ["mod rust_mod a [conditional] build"]
    );
    assert_eq!(
        refs("#![cfg(test)]\nmod a;\n"),
        ["mod rust_mod a [conditional] build"]
    );
    assert_eq!(
        refs("mod m {\n#![cfg(windows)]\nmod a;\n}\nmod b;"),
        ["mod rust_mod b [] build"]
    );
}

#[test]
fn includes_and_anchors() {
    let src = r#"
const A: &str = include_str!("a.txt");
static B: &[u8] = include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/data/b.bin"));
include!(concat!(env!("OUT_DIR"), "/gen.rs"));
const C: &str = include_str!(concat!("x/", env!("PROFILE"), ".txt"));
const D: &str = std::include_str!("../d.txt");
const E: &str = include_str!(concat!(file!(), ".snap"));
include!("parts/generated_by_hand.rs");
"#;
    assert_eq!(
        refs(src),
        [
            "embed file_dir a.txt [] build",
            "embed crate_root data/b.bin [] build",
            "embed out_dir $OUT_DIR/gen.rs [] build !generated_file",
            "embed file_dir x/*.txt [] build !env_dependent",
            "embed file_dir ../d.txt [] build",
            "embed file_dir lib.rs.snap [] build",
            "embed file_dir parts/generated_by_hand.rs [] build",
            "mod file_dir parts/generated_by_hand.rs [] build",
        ]
    );
}

#[test]
fn chars_and_lifetimes_do_not_break_extraction() {
    let src = r#"
fn f<'a>(x: &'a str) -> char { '"' }
mod after1;
fn g() -> char { '\'' }
mod after2;
fn h<'b>() { 'outer: loop { break 'outer; } }
const Q: char = '{';
mod after3;
"#;
    assert_eq!(
        refs(src),
        [
            "mod rust_mod after1 [] build",
            "mod rust_mod after2 [] build",
            "mod rust_mod after3 [] build",
        ]
    );
}

#[test]
fn canonicalizing_a_fixture_directory_does_not_glob_its_siblings() {
    assert_eq!(
        refs(
            r#"fn f() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../fixtures/project").canonicalize().expect("fixture");
    std::fs::read(root.join("data.json"));
}"#
        ),
        [
            "asset crate_root ../fixtures/project [] runtime",
            "fs_read crate_root ../fixtures/project/data.json [] runtime",
        ]
    );
}

#[test]
fn canonical_paths_keep_known_directories_around_dynamic_components() {
    assert_eq!(
        refs(
            r#"fn f(case: &str) {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures").join(case).canonicalize().unwrap();
    std::fs::read(dir.join("data.json"));
    std::fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures").canonicalize().unwrap()
        .join(format!("{case}/leaf")).parent().unwrap().join("data.json"));
}"#
        ),
        [
            "asset crate_root fixtures/* [] runtime",
            "fs_read crate_root fixtures/*/data.json [] runtime",
            "fs_read crate_root fixtures/*/data.json [] runtime",
        ]
    );
}

#[test]
fn canonical_pattern_parent_ignores_trailing_separators_and_dots() {
    for suffix in ["leaf/", "leaf//", "leaf/.", "leaf/./"] {
        let src = r#"fn f(case: &str) {
    std::fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures").canonicalize().unwrap()
        .join(format!("{case}/LEAF")).parent().unwrap().join("data.json"));
}"#
        .replace("LEAF", suffix);
        assert_eq!(
            refs(&src),
            ["fs_read crate_root fixtures/*/data.json [] runtime"],
            "{suffix}"
        );
    }
}

#[test]
fn canonical_parents_distinguish_joined_leaves_from_filename_suffixes() {
    assert_eq!(
        refs(
            r#"fn f(case: &str) {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures").join(case).canonicalize().unwrap();
    std::fs::read(dir.join("leaf").parent().unwrap().join("data.json"));
    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/project").canonicalize().unwrap();
    std::fs::read(PathBuf::from(format!("{}.bak", base.display())).parent().unwrap().join("input.txt"));
}"#
        ),
        [
            "asset crate_root fixtures/* [] runtime",
            "fs_read crate_root fixtures/*/data.json [] runtime",
            "asset crate_root fixtures/project [] runtime",
            "fs_read crate_root fixtures/project/../input.txt [] runtime",
        ]
    );
}

#[test]
fn paths_follow_block_scope_and_do_not_leak_into_other_functions() {
    let src = r#"
fn one() {
    let path = "outer.txt";
    { let path = "inner.txt"; std::fs::read(path); }
    std::fs::read(path);
}
fn two(path: &str) { std::fs::read(path); }
"#;
    assert_eq!(
        refs(src),
        [
            "fs_read cwd inner.txt [] runtime !cwd_dependent",
            "fs_read cwd outer.txt [] runtime !cwd_dependent",
            "fs_read cwd <unknown> [] runtime !computed_specifier",
        ]
    );
}

#[test]
fn cfg_if_constants_remain_visible_in_the_enclosing_scope() {
    let unix_branch = r#"
cfg_if::cfg_if! {
    if #[cfg(unix)] {
        const FIXTURE: &str = "fixtures/unix.txt";
    } else {
        const FIXTURE: &str = "fixtures/other.txt";
    }
}
#[test]
fn reads_fixture() {
    std::fs::read(FIXTURE);
}
"#;
    assert_eq!(
        refs(unix_branch),
        ["fs_read crate_root fixtures/unix.txt [] runtime"]
    );

    let else_branch = r#"
cfg_if::cfg_if! {
    if #[cfg(windows)] {
        const FIXTURE: &str = "fixtures/win.txt";
    } else {
        const FIXTURE: &str = "fixtures/fallback.txt";
    }
}
#[test]
fn reads_fixture() {
    std::fs::read(FIXTURE);
}
"#;
    assert_eq!(
        refs(else_branch),
        ["fs_read crate_root fixtures/fallback.txt [] runtime"]
    );

    let unknown_branch = r#"
cfg_if::cfg_if! {
    if #[cfg(feature = "alt")] {
        const FIXTURE: &str = "fixtures/alt.txt";
    } else {
        const FIXTURE: &str = "fixtures/default.txt";
    }
}
#[test]
fn reads_fixture() {
    std::fs::read(FIXTURE);
}
"#;
    assert_eq!(
        refs(unknown_branch),
        ["fs_read crate_root <unknown> [] runtime !computed_specifier"]
    );

    let shadowed_unknown = r#"
const FILE: &str = "unused.txt";
#[test]
fn reads_shadowed() {
    cfg_if::cfg_if! {
        if #[cfg(feature = "alt")] {
            const FILE: &str = "fixtures/alt.txt";
        }
    }
    std::fs::read(FILE);
}
#[test]
fn reads_outer() {
    std::fs::read(FILE);
}
"#;
    assert_eq!(
        refs(shadowed_unknown),
        [
            "fs_read crate_root <unknown> [] runtime !computed_specifier",
            "fs_read crate_root unused.txt [] runtime",
        ]
    );
}

#[test]
fn copying_into_a_temporary_directory_preserves_the_source_dependency() {
    let src = r#"
#[test]
fn copies_fixture() {
    let dir = tempfile::tempdir().unwrap();
    let dst = dir.path().join("data.txt");
    std::fs::copy("fixtures/data.txt", &dst).unwrap();
    std::fs::read_to_string(&dst).unwrap();
}
"#;
    let got = refs(src);
    assert!(
        got.iter()
            .any(|r| r == "fs_read crate_root fixtures/data.txt [] runtime"),
        "{got:?}"
    );

    for helper in [
        r#"
#[test]
fn helper_populate() {
    let dir = tempfile::tempdir().unwrap();
    let dst = dir.path().join("data.txt");
    setup_fixture("fixtures", dir.path());
    std::fs::read_to_string(&dst).unwrap();
}
"#,
        r#"
#[test]
fn command_populate() {
    let dir = tempfile::tempdir().unwrap();
    let dst = dir.path().join("data.txt");
    std::process::Command::new("cp").arg("fixtures/data.txt").arg(&dst).status().unwrap();
    std::fs::read_to_string(&dst).unwrap();
}
"#,
        r#"
#[test]
fn constructor_populate() {
    let dir = tempfile::tempdir().unwrap();
    let dst = dir.path().join("data.txt");
    Fixture::new("fixtures/basic", dir.path());
    std::fs::read(&dst).unwrap();
}
"#,
        r#"
#[test]
fn macro_populate() {
    let dir = tempfile::tempdir().unwrap();
    let dst = dir.path().join("data.txt");
    duct::cmd!("cp", "fixtures/data.txt", &dst).run().unwrap();
    std::fs::read_to_string(&dst).unwrap();
}
"#,
        r#"
#[test]
fn converted_alias_escape() {
    let dir = tempfile::tempdir().unwrap();
    let dst = dir.path().join("data.txt").display().to_string();
    std::process::Command::new("cp").arg("fixtures/data.txt").arg(&dst).status().unwrap();
    std::fs::read(dir.path().join("data.txt")).unwrap();
}
"#,
    ] {
        assert_eq!(refs(helper).len(), 1, "{helper}");
    }
}

#[test]
fn use_imports_shadow_outer_constants_instead_of_resolving_unrelated_values() {
    let src = r#"
const FILE: &str = "unused.txt";
mod common {
    pub const FILE: &str = "fixtures/data.txt";
}
#[test]
fn reads_imported() {
    use common::FILE;
    std::fs::read(FILE);
}
#[test]
fn reads_outer() {
    std::fs::read(FILE);
}
"#;
    assert_eq!(
        refs(src),
        [
            "fs_read crate_root <unknown> [] runtime !computed_specifier",
            "fs_read crate_root unused.txt [] runtime",
        ]
    );

    let mut stress = String::from("mod empty {}\n");
    for i in 0..1_000 {
        stress.push_str(&format!("const C{i}: &str = \"f{i}.txt\";\n"));
    }
    for i in 0..1_000 {
        stress.push_str(&format!("fn b{i}() {{ use empty::*; }}\n"));
    }
    stress.push_str("#[test]\nfn reads_glob() { use empty::*; std::fs::read(C0); }\n");
    stress.push_str("#[test]\nfn reads_after() { std::fs::read(C0); }\n");
    assert_eq!(
        refs(&stress),
        [
            "fs_read crate_root <unknown> [] runtime !computed_specifier",
            "fs_read crate_root f0.txt [] runtime",
        ]
    );

    let super_import = r#"
const FIXTURE: &str = "fixtures/data.txt";
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reads_via_glob() {
        std::fs::read(FIXTURE);
    }
}
#[cfg(test)]
mod tests_named {
    use super::FIXTURE;
    #[test]
    fn reads_via_named() {
        std::fs::read(FIXTURE);
    }
}
"#;
    assert_eq!(
        refs(super_import),
        [
            "fs_read crate_root fixtures/data.txt [conditional] runtime",
            "fs_read crate_root fixtures/data.txt [conditional] runtime",
        ]
    );

    let shadowed_super = r#"
const FIXTURE: &str = "fixtures/real.txt";
mod child {
    const FIXTURE: &str = "fixtures/decoy.txt";
    #[test]
    fn reads_parent_named() {
        use super::FIXTURE;
        std::fs::read(FIXTURE);
    }
    #[test]
    fn reads_parent_glob() {
        use super::*;
        std::fs::read(FIXTURE);
    }
    #[test]
    fn reads_child() {
        std::fs::read(FIXTURE);
    }
}
"#;
    assert_eq!(
        refs(shadowed_super),
        [
            "fs_read crate_root <unknown> [] runtime !computed_specifier",
            "fs_read crate_root <unknown> [] runtime !computed_specifier",
            "fs_read crate_root fixtures/decoy.txt [] runtime",
        ]
    );
}

#[test]
fn fresh_temporary_paths_do_not_hide_repository_reads() {
    let src = r#"
#[test] fn example() {
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("out/result.txt");
    std::fs::read(&file);
    std::fs::read_dir(tmp.path());
    let file = "fixtures/result.txt";
    std::fs::read(file);
    std::fs::read(tmp.path().join(env!("CARGO_MANIFEST_DIR")).join("real.txt"));
}
"#;
    assert_eq!(
        refs(src),
        [
            "fs_read crate_root fixtures/result.txt [] runtime",
            "fs_read crate_root real.txt [] runtime",
        ]
    );
}

#[test]
fn uncertain_bindings_never_turn_a_repository_read_into_a_temporary_read() {
    for code in [
        "let mut file = tmp.path().join(\"out\"); file = other; std::fs::read(file);",
        r#"let mut part = "child"; part = "../escape"; std::fs::read(tmp.path().join(part));"#,
        r#"std::os::unix::fs::symlink("fixture", &file); std::fs::read(file);"#,
        "for file in paths { std::fs::read(file); }",
        "let (file, _) = paths; std::fs::read(file);",
        "paths.map(|file| std::fs::read(file));",
        "let file = std::env::temp_dir().join(\"input\"); std::fs::read(file);",
    ] {
        let src = format!(
            r#"fn f() {{
            let tmp = tempfile::TempDir::new().unwrap();
            let file = tmp.path().join("out");
            {code}
        }}"#
        );
        assert_eq!(refs(&src).len(), 1, "{code}");
    }
}

#[test]
fn possible_escapes_from_temporary_directories_are_not_discarded() {
    for path in [
        "tmp.path().join(name)",
        "tmp.path().join(\"../outside\")",
        "tmp.path().parent().unwrap()",
        "tmp.path().join(\"C:/outside\")",
        "tmp.path().join(\"..\\\\outside\")",
        "tmp.path().canonicalize().unwrap()",
    ] {
        let src =
            format!("fn f() {{ let tmp = tempfile::tempdir().unwrap(); std::fs::read({path}); }}");
        assert_eq!(refs(&src).len(), 1, "{path}");
    }
}

#[test]
fn runtime_reads() {
    let src = r#"
use std::fs::read_to_string as rts;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
const CFG: &str = "conf/app.toml";
fn main() {
    let _ = std::fs::read_to_string("cfg.toml");
    let _ = fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join("x.json"));
    let _ = File::open(format!("{}/y", env!("CARGO_MANIFEST_DIR")));
    let _ = rts("z");
    let _ = fs::read_dir("assets");
    let _ = fs::read(CFG);
    let _ = fs::read(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("a").join("b.txt"));
    let _ = fs::metadata("maybe");
    let _ = tokio::fs::read(name);
    let _ = reader.read(&mut buf);
}
fn read(x: u8) {}
"#;
    assert_eq!(
        refs(src),
        [
            "fs_read cwd cfg.toml [] runtime !cwd_dependent",
            "fs_read crate_root x.json [] runtime",
            "fs_read crate_root y [] runtime",
            "fs_read cwd z [] runtime !cwd_dependent",
            "fs_read_dir cwd assets [] runtime !cwd_dependent",
            "fs_read cwd conf/app.toml [] runtime !cwd_dependent",
            "fs_read crate_root a/b.txt [] runtime",
            "fs_read cwd maybe [optional] runtime !cwd_dependent",
            "fs_read cwd <unknown> [] runtime !computed_specifier",
        ]
    );
}

#[test]
fn tests_and_build_scripts_run_in_the_crate_root() {
    assert_eq!(
        refs_at(
            "/p/tests/it.rs",
            r#"fn t() { std::fs::read("fixtures/a.json"); }"#
        ),
        ["fs_read crate_root fixtures/a.json [] runtime"]
    );
    assert_eq!(
        refs(r#"#[test] fn t() { std::fs::read("f.txt"); } fn u() { std::fs::read("g.txt"); }"#),
        [
            "fs_read crate_root f.txt [] runtime",
            "fs_read cwd g.txt [] runtime !cwd_dependent",
        ]
    );
    assert_eq!(
        refs(
            r#"#[cfg(test)] mod tests { #[tokio::test] async fn t() { std::fs::read("f.txt"); } }"#
        ),
        ["fs_read crate_root f.txt [conditional] runtime"]
    );
}

fn by_build(src: &str) -> (Vec<String>, Vec<String>) {
    let options = options();
    let interner = PathInterner::new();
    let p = Path::new("/r/src/lib.rs");
    let cx = ExtractCx {
        file: interner.intern(p),
        path: p,
        options: &options,
    };
    let mut sink = RefSink::new();
    RustLanguage::new().extract(src.as_bytes(), &cx, &mut sink);
    let of = |test: bool| {
        sink.refs()
            .iter()
            .filter(|r| r.flags.contains(turborepo_trace_core::RefFlags::TEST) == test)
            .map(|r| r.spec.to_string())
            .collect::<Vec<_>>()
    };
    (of(true), of(false))
}

#[test]
fn references_that_only_a_test_build_has() {
    let (tests, always) = by_build(
        r#"
mod parse;
const SCHEMA: &str = include_str!("schema.json");
#[cfg(test)]
mod tests;
#[cfg(test)]
mod inline {
    const ONE: &str = include_str!("fixtures/one.json");
    mod deeper;
}
#[test]
fn reads() { let _ = include_str!("fixtures/two.json"); }
#[cfg(all(test, unix))]
mod unix_tests;
"#,
    );
    assert_eq!(
        tests,
        [
            "tests",
            "fixtures/one.json",
            "inline::deeper",
            "fixtures/two.json",
            "unix_tests"
        ]
    );
    assert_eq!(always, ["parse", "schema.json"]);
    let (tests, always) = by_build(
        r#"
#[cfg(not(test))]
mod real;
#[cfg(any(test, feature = "testing"))]
mod support;
#[cfg(feature = "extra")]
mod extra;
"#,
    );
    assert_eq!(tests, [] as [&str; 0]);
    assert_eq!(always, ["real", "support", "extra"]);
    let (tests, always) = by_build("#![cfg(test)]\nmod cases;\n");
    assert_eq!((tests, always), (vec!["cases".to_owned()], vec![]));
}

#[test]
fn build_script_inputs() {
    let src = r#"
fn main() {
    println!("cargo:rerun-if-changed=src/x.c");
    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed={}", dir.display());
    println!("cargo:rerun-if-env-changed=CC");
    println!("cargo:rustc-link-lib=z\ncargo:rerun-if-changed=proto/");
    cc::Build::new().file("src/a.c").include("inc").compile("a");
    let s = std::fs::read_to_string("version.txt");
}
"#;
    assert_eq!(
        refs_at("/p/build.rs", src),
        [
            "fs_read crate_root src/x.c [] build",
            "fs_read crate_root build.rs [] build",
            "fs_read crate_root <unknown> [] build !computed_specifier",
            "shared_lib file_dir <unknown> [] build !env_dependent",
            "fs_read crate_root proto/ [] build",
            "fs_read crate_root src/a.c [] build",
            "fs_read_dir crate_root inc [] build",
            "fs_read crate_root version.txt [] runtime",
        ]
    );
    assert!(refs(r#"fn f() { b.file("x"); }"#).is_empty());
}

#[test]
fn macro_and_attribute_table() {
    let src = r#"
static ASSETS: Dir = include_dir!("$CARGO_MANIFEST_DIR/assets");
static M: Migrator = sqlx::migrate!();
static M2: Migrator = sqlx::migrate!("db/migrations");
#[derive(RustEmbed)]
#[folder = "public/"]
struct Public;
#[derive(Template)]
#[template(path = "index.html", escape = "none")]
struct Index;
#[cfg(windows)]
#[derive(RustEmbed)]
#[folder = "win/"]
struct Win;
"#;
    assert_eq!(
        refs(src),
        [
            "embed crate_root assets [] build",
            "embed crate_root migrations [] build",
            "embed crate_root db/migrations [] build",
            "embed crate_root public/ [] build",
            "embed askama_templates index.html [] build",
        ]
    );
}

#[test]
fn doc_comment_doctest_embeds_the_file() {
    assert_eq!(
        refs(r#"doc_comment::doctest!("../README.md");"#),
        ["embed file_dir ../README.md [] build"]
    );
}

#[test]
fn doc_includes_in_attributes() {
    let src = r#"
#![doc = include_str!("../README.md")]
#![cfg_attr(docsrs, doc = include_str!("../docs/extra.md"))]
#![cfg_attr(windows, doc = include_str!("../docs/win.md"))]
#[doc = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/examples/demo.md"))]
pub struct Demo;
#[doc = include_str!("../README.md")]
#[cfg(doctest)]
pub struct ReadmeDoctests;
#[doc = include_str!("../WIN.md")]
#[cfg(windows)]
pub struct WinDoc;
#[doc = concat!("```\n", include_str!("../examples/readme.rs"), "```\n")]
pub trait Traits {}
"#;
    assert_eq!(
        refs(src),
        [
            "embed file_dir ../README.md [] build",
            "embed file_dir ../docs/extra.md [conditional] build",
            "embed crate_root examples/demo.md [] build",
            "embed file_dir ../README.md [conditional] build",
            "embed file_dir ../examples/readme.rs [] build",
        ]
    );
}

#[test]
fn insta_snapshots() {
    let src = r#"
#[cfg(test)]
mod tests {
    #[test] fn a() { insta::assert_snapshot!(x); }
    #[test] fn b() { insta::assert_debug_snapshot!(y); assert_json_snapshot!(z); }
}
"#;
    assert_eq!(
        refs_at("/p/src/lib.rs", src),
        ["fs_read file_dir snapshots/*.snap [conditional] runtime"]
    );
}

#[test]
fn macro_rules_bodies_are_uncertain() {
    assert_eq!(
        refs("macro_rules! platforms { ($module:ident) => { mod $module; }; }"),
        ["mod rust_mod <unknown> [] build !computed_specifier"]
    );
    assert_eq!(
        refs("macro_rules! m { ($p:expr) => { include_str!($p) }; }"),
        ["embed file_dir <unknown> [] build !computed_specifier"]
    );
}

#[test]
fn prefilter_skips_files_without_triggers() {
    assert!(refs("fn main() { println!(\"hi\"); }").is_empty());
}

#[test]
fn unterminated_input_reports_parse_incomplete() {
    let options = options();
    let interner = PathInterner::new();
    let p = Path::new("/p/src/lib.rs");
    let cx = ExtractCx {
        file: interner.intern(p),
        path: p,
        options: &options,
    };
    let mut sink = RefSink::new();
    RustLanguage::new().extract(b"mod a; /* mod b;", &cx, &mut sink);
    assert_eq!(sink.refs().len(), 1);
    assert_eq!(sink.diagnostics().len(), 1);
}

#[test]
fn deeply_nested_parens_and_path_constructors_emit_overflow_without_stack_overflow() {
    let options = options();
    let interner = PathInterner::new();
    let p = Path::new("/p/src/lib.rs");
    let cx = ExtractCx {
        file: interner.intern(p),
        path: p,
        options: &options,
    };
    for src in [
        format!(
            "const _: &str = \"CARGO_MANIFEST_DIR\"; fn f() {{ let _ = {}1{}; }}\n",
            "(".repeat(10_000),
            ")".repeat(10_000)
        ),
        format!(
            "fn f() {{ let _ = {}env!(\"CARGO_MANIFEST_DIR\"){}; }}\n",
            "Path::new(".repeat(2_000),
            ")".repeat(2_000)
        ),
    ] {
        let mut sink = RefSink::new();
        RustLanguage::new().extract(src.as_bytes(), &cx, &mut sink);
        let overflowed = sink
            .take_facts()
            .iter()
            .filter_map(|f| turborepo_trace_core::names::Names::decode(f))
            .any(|d| d.overflow);
        assert!(overflowed, "expected overflow fact for deeply nested input");
    }
}
