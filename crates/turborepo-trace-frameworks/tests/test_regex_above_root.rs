#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::Path;

use turborepo_trace_frameworks::{JsRegex, TestDiscovery, TestPattern};

fn is_test(regex: &str, root: &str, rel: &str) -> bool {
    let root = Path::new(root);
    let d = TestDiscovery {
        roots: vec![root.to_path_buf()],
        include: vec![TestPattern::Regex(JsRegex::new(regex, ""))],
        absolute: true,
        ..TestDiscovery::default()
    };
    d.matcher().rooted(root).is_test(&root.join(rel))
}

#[test]
fn a_test_regex_without_a_slash_after_a_name_above_the_root_keeps_its_tests() {
    let mut lost = Vec::new();
    for re in [
        "repo.*[.]test[.]js$",
        "work.*[.]test[.]js$",
        r"repo[\\/]src[\\/].*\.test\.js$",
        "repo[/]src[/].*[.]test[.]js$",
        "work.repo.src.*[.]test[.]js$",
    ] {
        assert!(
            regex::Regex::new(&re.replace(r"[\\/]", "[/]"))
                .unwrap()
                .is_match("/work/repo/src/a.test.js"),
            "{re}"
        );
        if !is_test(re, "/work/repo", "src/a.test.js") {
            lost.push(re);
        }
        assert!(!is_test(re, "/ci/checkout", "src/a.test.js"), "{re}");
    }
    assert!(lost.is_empty(), "no test by: {lost:?}");
}
