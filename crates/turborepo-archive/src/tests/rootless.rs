//! An empty layout root accepts archives without a top-level directory.
use super::*;

fn rootless(files: &[&str], bytes: Vec<u8>, format: Format) -> Result<ExtractedArtifact, Error> {
    let layout = Layout {
        root: "",
        required_files: files,
    };
    extract(&verified(bytes), format, limits(), layout)
}

#[test]
fn entry_names_are_never_normalized() {
    let bytes = tar(&[("bin/tool", Regular, b"tool")]);
    assert_err(rootless(&["tool"], bytes, Tar), LayoutMismatch);
    for name in [
        "./bin/tool",
        "/bin/tool",
        "../bin/tool",
        "bin/../tool",
        "bin//tool",
    ] {
        let bytes = tar(&[(name, Regular, b"tool")]);
        assert_err(rootless(&["bin/tool"], bytes, Tar), UnsafePath);
    }
    #[cfg(unix)]
    for target in ["../escape", "../root/bin/tool"] {
        let bytes = tar_with_links(&[
            ("bin/tool", Regular, b"tool", ""),
            ("link", Kind::Symlink, b"", target),
        ]);
        assert_err(rootless(&["bin/tool"], bytes, Tar), UnsafeLink);
    }
}

#[test]
fn the_synthetic_root_does_not_spend_the_callers_budgets() {
    let deep = "a/b/c/d/e/f/g/tool";
    let files: Vec<_> = (0..31).map(|i| format!("f{i}")).collect();
    let mut entries: Vec<_> = files
        .iter()
        .map(|f| (f.as_str(), Regular, &b""[..]))
        .collect();
    entries.push(("bin", Regular, b"tool"));
    assert!(rootless(&["bin"], tar(&entries), Tar).is_ok());
    entries.push(("extra", Regular, b""));
    let error = rootless(&["bin"], tar(&entries), Tar).err().unwrap();
    assert!(matches!(error, LimitExceeded), "{error}");
    assert!(rootless(&[deep], tar(&[(deep, Regular, b"tool")]), Tar).is_ok());
    let deeper = "a/b/c/d/e/f/g/h/tool";
    let error = rootless(&[deeper], tar(&[(deeper, Regular, b"tool")]), Tar)
        .err()
        .unwrap();
    assert!(matches!(error, LimitExceeded), "{error}");
}
