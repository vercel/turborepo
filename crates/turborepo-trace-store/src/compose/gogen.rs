pub(super) fn missing_package_dir(
    from: &str,
    detail: &str,
    is_node: impl Fn(&str) -> bool,
) -> Option<String> {
    let rest = detail.strip_prefix("package ")?;
    let (import, module) = rest.split_once(" is not in main module ")?;
    let sub = import.strip_prefix(module)?.strip_prefix('/')?;
    if !from.ends_with(".go") || sub.is_empty() || module.contains(' ') {
        return None;
    }
    let mut dir = from.rsplit_once('/').map_or("", |(d, _)| d);
    loop {
        let go_mod = if dir.is_empty() {
            "go.mod".to_owned()
        } else {
            format!("{dir}/go.mod")
        };
        if is_node(&go_mod) {
            return Some(if dir.is_empty() {
                sub.to_owned()
            } else {
                format!("{dir}/{sub}")
            });
        }
        if dir.is_empty() {
            return None;
        }
        dir = dir.rsplit_once('/').map_or("", |(d, _)| d);
    }
}

pub(super) fn below(output: &str, dir: &str) -> bool {
    output.is_empty()
        || dir == output
        || dir.strip_prefix(output).is_some_and(|r| r.starts_with('/'))
}

#[cfg(test)]
mod tests {
    use super::*;

    const DETAIL: &str = "package example.test/ledger/server/gen/acme/ledger/v1 is not in main \
                          module example.test/ledger/server";

    #[test]
    fn the_directory_is_the_import_below_the_module_root() {
        let nodes = ["services/ledger/server/go.mod", "go.mod"];
        let is_node = |p: &str| nodes.contains(&p);
        assert_eq!(
            missing_package_dir("services/ledger/server/api/handlers.go", DETAIL, is_node)
                .as_deref(),
            Some("services/ledger/server/gen/acme/ledger/v1")
        );
        assert_eq!(
            missing_package_dir(
                "tools/x.go",
                "package m/gen/v1 is not in main module m",
                is_node
            )
            .as_deref(),
            Some("gen/v1")
        );
        assert_eq!(
            missing_package_dir("services/ledger/server/api/handlers.go", DETAIL, |_| false),
            None
        );
        assert_eq!(
            missing_package_dir(
                "a/b.go",
                "no required module provides package x.test/y",
                is_node
            ),
            None
        );
        assert_eq!(
            missing_package_dir("a/b.ts", "cannot resolve './gen/x' from a/b.ts", is_node),
            None
        );
        assert_eq!(
            missing_package_dir(
                "a/b.go",
                "package other.test/x is not in main module m",
                is_node
            ),
            None
        );
    }

    #[test]
    fn output_directories() {
        assert!(below(
            "services/ledger/server/gen",
            "services/ledger/server/gen/acme/ledger/v1"
        ));
        assert!(below(
            "services/ledger/server/gen",
            "services/ledger/server/gen"
        ));
        assert!(!below(
            "services/ledger/server/gen",
            "services/ledger/server/generated"
        ));
        assert!(!below(
            "services/ledger/server/gen",
            "services/ledger/server"
        ));
        assert!(below("", "anything"));
    }
}
