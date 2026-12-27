//! Structured types for Bun lockfile data.
//!
//! This module provides strongly-typed representations of Bun lockfile concepts
//! to replace error-prone string parsing throughout the codebase.

use std::fmt;

/// Represents a package key in the Bun lockfile's packages section.
///
/// Package keys can take several forms:
/// - Simple: `"lodash"` - top-level package
/// - Scoped: `"@babel/core"` - scoped package
/// - Nested: `"parent/dep"` - nested under parent
/// - ScopedNested: `"@scope/parent/dep"` - nested under scoped parent
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) enum PackageKey {
    /// Top-level package (e.g., "lodash")
    Simple(String),
    /// Scoped package (e.g., "@babel/core")
    Scoped { scope: String, name: String },
    /// Nested under parent (e.g., "parent/dep")
    Nested { parent: String, name: String },
    /// Nested under scoped parent (e.g., "@scope/parent/dep")
    ScopedNested {
        scope: String,
        parent: String,
        name: String,
    },
}

impl PackageKey {
    /// Parse a package key string into its structured form.
    pub(crate) fn parse(s: &str) -> Self {
        let slash_count = s.bytes().filter(|b| *b == b'/').count();
        if s.starts_with('@') && slash_count == 1 {
            if let Some(first_slash) = s.find('/') {
                return Self::Scoped {
                    scope: s[1..first_slash].to_string(),
                    name: s[first_slash + 1..].to_string(),
                };
            }

            return Self::Simple(s.to_string());
        }

        if let Some((parent, name)) = split_nested_key(s) {
            if let Some(stripped_parent) = parent.strip_prefix('@')
                && let Some(first_slash) = stripped_parent.find('/')
            {
                return Self::ScopedNested {
                    scope: stripped_parent[..first_slash].to_string(),
                    parent: stripped_parent[first_slash + 1..].to_string(),
                    name: name.to_string(),
                };
            }

            Self::Nested {
                parent: parent.to_string(),
                name: name.to_string(),
            }
        } else {
            Self::Simple(s.to_string())
        }
    }

    /// Returns the package name component.
    pub(crate) fn name(&self) -> &str {
        match self {
            Self::Simple(name) => name,
            Self::Scoped { name, .. } => name,
            Self::Nested { name, .. } => name,
            Self::ScopedNested { name, .. } => name,
        }
    }

    /// Returns true if this key is workspace-prefixed (nested under a workspace
    /// name).
    #[cfg(test)]
    pub(crate) fn is_workspace_prefixed(
        &self,
        workspace_names: &std::collections::HashSet<String>,
    ) -> bool {
        match self {
            Self::Nested { parent, .. } => workspace_names.contains(parent),
            Self::ScopedNested { scope, parent, .. } => {
                workspace_names.contains(&format!("@{scope}/{parent}"))
            }
            _ => false,
        }
    }

    /// Remove workspace prefix, returning the dealiased key.
    ///
    /// For example, `"workspace/package"` becomes `"package"`.
    /// For `"@babel/workspace/package"` becomes `"package"` (not
    /// `"@babel/package"`). Returns `None` if this key is not
    /// workspace-prefixed.
    pub(crate) fn dealias(&self) -> Option<Self> {
        match self {
            Self::Nested { name, .. } => Some(Self::Simple(name.clone())),
            // For ScopedNested, the scope is part of the workspace name,
            // so we just return the bare package name
            Self::ScopedNested { name, .. } => Some(Self::Simple(name.clone())),
            _ => None,
        }
    }

    /// Returns the parent component if this is a nested key.
    pub(crate) fn parent(&self) -> Option<String> {
        match self {
            Self::Nested { parent, .. } => Some(parent.clone()),
            Self::ScopedNested { scope, parent, .. } => Some(format!("@{scope}/{parent}")),
            _ => None,
        }
    }

    /// Returns true if this key is a valid top-level package name, either a
    /// non-empty unscoped name or a `@scope/name` with both parts non-empty.
    pub(crate) fn is_top_level(&self) -> bool {
        match self {
            Self::Simple(name) => !name.is_empty() && !name.starts_with('@'),
            Self::Scoped { scope, name } => !scope.is_empty() && !name.is_empty(),
            Self::Nested { .. } | Self::ScopedNested { .. } => false,
        }
    }
}

fn split_nested_key(s: &str) -> Option<(&str, &str)> {
    if let Some(scoped_child_pos) = s.rfind("/@") {
        let child = &s[scoped_child_pos + 1..];
        if child[1..].matches('/').count() == 1 {
            return Some((&s[..scoped_child_pos], child));
        }
    }

    let slash_pos = s.rfind('/')?;
    Some((&s[..slash_pos], &s[slash_pos + 1..]))
}

/// End offset of the first package-name segment in `rest`.
fn segment_end(rest: &str) -> usize {
    if rest.starts_with('@') {
        match rest.find('/') {
            Some(s) => rest[s + 1..].find('/').map_or(rest.len(), |e| s + 1 + e),
            None => rest.len(),
        }
    } else {
        rest.find('/').unwrap_or(rest.len())
    }
}

/// Number of package-name segments in an install key (`@a/b/c` is two).
pub(super) fn install_depth(key: &str) -> usize {
    if key.is_empty() {
        return 0;
    }
    let mut depth = 0;
    let mut rest = key;
    while !rest.is_empty() {
        depth += 1;
        let end = segment_end(rest);
        if end >= rest.len() {
            break;
        }
        rest = &rest[end + 1..];
    }
    depth
}

/// Immediate parent install key as a slice of `key`, or `""` for a root key.
pub(super) fn install_parent(key: &str) -> &str {
    let mut start = 0;
    let mut i = 0;
    while i < key.len() {
        start = i;
        let end = segment_end(&key[i..]);
        if i + end >= key.len() {
            break;
        }
        i += end + 1;
    }
    if start == 0 { "" } else { &key[..start - 1] }
}

/// Install scopes to search from `key`, nearest first, ending at the root.
pub(super) fn install_ancestors(key: &str) -> Vec<&str> {
    if key.is_empty() {
        return vec![""];
    }
    let mut starts = Vec::new();
    let mut rest = key;
    let mut offset = 0;
    while !rest.is_empty() {
        starts.push(offset);
        let end = segment_end(rest);
        if end >= rest.len() {
            break;
        }
        offset += end + 1;
        rest = &key[offset..];
    }
    let mut ancestors = Vec::with_capacity(starts.len() + 2);
    ancestors.push(key);
    for &start in starts.iter().skip(1).rev() {
        ancestors.push(&key[..start - 1]);
    }
    if ancestors.last() != Some(&"") {
        ancestors.push("");
    }
    ancestors
}

impl fmt::Display for PackageKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Simple(name) => write!(f, "{name}"),
            Self::Scoped { scope, name } => write!(f, "@{scope}/{name}"),
            Self::Nested { parent, name } => write!(f, "{parent}/{name}"),
            Self::ScopedNested {
                scope,
                parent,
                name,
            } => write!(f, "@{scope}/{parent}/{name}"),
        }
    }
}

impl From<&str> for PackageKey {
    fn from(s: &str) -> Self {
        Self::parse(s)
    }
}

impl From<String> for PackageKey {
    fn from(s: String) -> Self {
        Self::parse(&s)
    }
}

/// Represents a package identifier in the format `name@version` or
/// `name@protocol:details`.
///
/// Package idents can be:
/// - Registry: `"react@18.0.0"` - npm registry package
/// - Workspace: `"@repo/ui@workspace:packages/ui"` - workspace package
/// - Git: `"pkg@git+https://github.com/user/repo"` - git package
/// - Other protocols: link, file, tarball, root
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum PackageIdent {
    /// Registry package: name@version
    Registry { name: String, version: String },
    /// Workspace package: name@workspace:path
    Workspace { name: String, path: String },
    /// Git package: name@git+url or name@github:user/repo
    Git {
        name: String,
        url: String,
        rev: Option<String>,
    },
    /// Link package: name@link:path
    Link { name: String, path: String },
    /// File package: name@file:path
    File { name: String, path: String },
    /// Tarball package: name@./local.tgz or name@https://host/remote.tgz
    Tarball { name: String, url: String },
    /// Root package: name@root:
    Root { name: String },
}

/// Split a `name@specifier` ident at the `@` that ends the package name.
///
/// A package name is either `name` or `@scope/name`, so the separator is the
/// first `@` after an optional leading scope marker. Any later `@` belongs to
/// the specifier, as in the userinfo of `pkg@git+ssh://git@host/repo.git` or
/// the scope in `@scope/pkg@https://host/@scope/pkg/-/pkg-1.0.0.tgz`; splitting
/// from the right cuts the ident inside those URLs.
pub(super) fn split_ident(s: &str) -> Option<(&str, &str)> {
    let start = usize::from(s.starts_with('@'));
    let at = start + s[start..].find('@')?;
    Some((&s[..at], &s[at + 1..]))
}

impl PackageIdent {
    /// Parse a package ident string.
    pub(crate) fn parse(s: &str) -> Self {
        if let Some((name, rest)) = split_ident(s) {
            // Handle workspace protocol
            if let Some(path) = rest.strip_prefix("workspace:") {
                return Self::Workspace {
                    name: name.to_string(),
                    path: path.to_string(),
                };
            }

            // Handle git protocols
            if rest.starts_with("git+") || rest.starts_with("github:") {
                return Self::Git {
                    name: name.to_string(),
                    url: rest.to_string(),
                    rev: None,
                };
            }

            // Handle link protocol
            if let Some(path) = rest.strip_prefix("link:") {
                return Self::Link {
                    name: name.to_string(),
                    path: path.to_string(),
                };
            }

            // Handle file protocol
            if let Some(path) = rest.strip_prefix("file:") {
                return Self::File {
                    name: name.to_string(),
                    path: path.to_string(),
                };
            }

            // Handle tarballs. Bun classifies a resolution as a tarball purely
            // by extension; local ones are stored as the relative path given in
            // package.json (`./vendor/foo.tgz`), remote ones as the URL.
            if rest.ends_with(".tgz") || rest.ends_with(".tar.gz") {
                return Self::Tarball {
                    name: name.to_string(),
                    url: rest.to_string(),
                };
            }

            // Handle root
            if rest == "root:" || rest.is_empty() && s.ends_with("@root:") {
                return Self::Root {
                    name: name.to_string(),
                };
            }

            // Default to registry package
            Self::Registry {
                name: name.to_string(),
                version: rest.to_string(),
            }
        } else {
            // No @ found, treat as simple name with unknown version
            Self::Registry {
                name: s.to_string(),
                version: String::new(),
            }
        }
    }

    /// Returns the package name.
    pub(crate) fn name(&self) -> &str {
        match self {
            Self::Registry { name, .. }
            | Self::Workspace { name, .. }
            | Self::Git { name, .. }
            | Self::Link { name, .. }
            | Self::File { name, .. }
            | Self::Tarball { name, .. }
            | Self::Root { name } => name,
        }
    }

    /// Returns the version for registry packages.
    #[cfg(test)]
    pub(crate) fn version(&self) -> Option<&str> {
        match self {
            Self::Registry { version, .. } => Some(version),
            _ => None,
        }
    }

    /// Returns the workspace path if this is a workspace ident.
    pub(crate) fn workspace_path(&self) -> Option<&str> {
        match self {
            Self::Workspace { path, .. } => Some(path),
            _ => None,
        }
    }

    /// Returns true if this is a workspace ident.
    pub(crate) fn is_workspace(&self) -> bool {
        matches!(self, Self::Workspace { .. })
    }

    /// Returns true if this is a file, link, or tarball ident.
    /// These package types are written without a registry element:
    /// `[ident, INFO]`, plus a trailing integrity for tarballs.
    pub(crate) fn is_local_package(&self) -> bool {
        matches!(
            self,
            Self::File { .. } | Self::Link { .. } | Self::Tarball { .. }
        )
    }

    /// Returns true if this is a `name@root:` ident, i.e. a dependency on the
    /// root package itself. Written as `[ident, { bin, binDir }]`.
    pub(crate) fn is_root(&self) -> bool {
        matches!(self, Self::Root { .. })
    }
}

impl fmt::Display for PackageIdent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Registry { name, version } => write!(f, "{name}@{version}"),
            Self::Workspace { name, path } => write!(f, "{name}@workspace:{path}"),
            Self::Git { name, url, .. } => write!(f, "{name}@{url}"),
            Self::Link { name, path } => write!(f, "{name}@link:{path}"),
            Self::File { name, path } => write!(f, "{name}@file:{path}"),
            Self::Tarball { name, url } => write!(f, "{name}@{url}"),
            Self::Root { name } => write!(f, "{name}@root:"),
        }
    }
}

impl From<&str> for PackageIdent {
    fn from(s: &str) -> Self {
        Self::parse(s)
    }
}

impl From<String> for PackageIdent {
    fn from(s: String) -> Self {
        Self::parse(&s)
    }
}

/// Represents a version specification from package.json dependencies.
///
/// Version specs can be:
/// - Semver: `"^1.0.0"`, `"~2.3.4"`, `">=1.0.0 <2.0.0"`
/// - Catalog: `"catalog:"` (default) or `"catalog:group"` (named)
/// - Workspace: workspace path reference
/// - Tag: `"latest"`, `"next"`
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum VersionSpec {
    /// Semver version or range
    Semver(String),
    /// Catalog reference: None = default catalog, Some(name) = named catalog
    Catalog { catalog: Option<String> },
    /// Workspace path
    Workspace(String),
    /// Tag (e.g., "latest", "next")
    Tag(String),
}

impl VersionSpec {
    /// Parse a version spec string.
    pub(crate) fn parse(s: &str) -> Self {
        // Handle catalog references
        if let Some(rest) = s.strip_prefix("catalog:") {
            return Self::Catalog {
                catalog: if rest.is_empty() {
                    None
                } else {
                    Some(rest.to_string())
                },
            };
        }

        // Check if it looks like a semver version
        if s.starts_with('^')
            || s.starts_with('~')
            || s.starts_with('=')
            || s.starts_with('>')
            || s.starts_with('<')
            || s.chars().next().is_some_and(|c| c.is_ascii_digit())
        {
            return Self::Semver(s.to_string());
        }

        // Check for workspace path (contains slash but not a URL)
        if s.contains('/') && !s.contains(':') {
            return Self::Workspace(s.to_string());
        }

        // Check for known tags
        if matches!(s, "latest" | "next" | "canary" | "beta" | "alpha") {
            return Self::Tag(s.to_string());
        }

        // Default to semver for anything else
        Self::Semver(s.to_string())
    }

    /// Returns true if this is a catalog reference.
    pub(crate) fn is_catalog(&self) -> bool {
        matches!(self, Self::Catalog { .. })
    }

    /// Returns the catalog name if this is a catalog reference.
    #[cfg(test)]
    pub(crate) fn catalog_name(&self) -> Option<&str> {
        match self {
            Self::Catalog { catalog } => catalog.as_deref(),
            _ => None,
        }
    }

    /// Returns the workspace path if this is a workspace reference.
    pub(crate) fn workspace_path(&self) -> Option<&str> {
        match self {
            Self::Workspace(path) => Some(path),
            _ => None,
        }
    }

    /// Returns true if this is a workspace reference.
    #[cfg(test)]
    pub(crate) fn is_workspace(&self) -> bool {
        matches!(self, Self::Workspace(_))
    }
}

impl fmt::Display for VersionSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Semver(v) => write!(f, "{v}"),
            Self::Catalog { catalog: None } => write!(f, "catalog:"),
            Self::Catalog {
                catalog: Some(name),
            } => write!(f, "catalog:{name}"),
            Self::Workspace(path) => write!(f, "{path}"),
            Self::Tag(tag) => write!(f, "{tag}"),
        }
    }
}

impl From<&str> for VersionSpec {
    fn from(s: &str) -> Self {
        Self::parse(s)
    }
}

impl From<String> for VersionSpec {
    fn from(s: String) -> Self {
        Self::parse(&s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_package_key_simple() {
        let key = PackageKey::parse("lodash");
        assert_eq!(key, PackageKey::Simple("lodash".to_string()));
        assert_eq!(key.name(), "lodash");
        assert_eq!(key.to_string(), "lodash");
        assert_eq!(key.parent(), None);
    }

    #[test]
    fn test_package_key_scoped() {
        let key = PackageKey::parse("@babel/core");
        assert_eq!(
            key,
            PackageKey::Scoped {
                scope: "babel".to_string(),
                name: "core".to_string()
            }
        );
        assert_eq!(key.name(), "core");
        assert_eq!(key.to_string(), "@babel/core");
        assert_eq!(key.parent(), None);
        assert!(key.is_top_level());
    }

    #[test]
    fn test_package_key_is_top_level() {
        assert!(PackageKey::parse("lodash").is_top_level());
        assert!(PackageKey::parse("@babel/core").is_top_level());
        assert!(!PackageKey::parse("").is_top_level());
        assert!(!PackageKey::parse("@").is_top_level());
        assert!(!PackageKey::parse("@scope").is_top_level());
        assert!(!PackageKey::parse("@scope/").is_top_level());
        assert!(!PackageKey::parse("@/pkg").is_top_level());
        assert!(!PackageKey::parse("parent/child").is_top_level());
        assert!(!PackageKey::parse("@scope/a/b").is_top_level());
    }

    #[test]
    fn test_package_key_nested() {
        let key = PackageKey::parse("parent/dep");
        assert_eq!(
            key,
            PackageKey::Nested {
                parent: "parent".to_string(),
                name: "dep".to_string()
            }
        );
        assert_eq!(key.name(), "dep");
        assert_eq!(key.to_string(), "parent/dep");
        assert_eq!(key.parent(), Some("parent".to_string()));

        let key = PackageKey::parse("grandparent/parent/dep");
        assert_eq!(key.name(), "dep");
        assert_eq!(key.parent(), Some("grandparent/parent".to_string()));

        let key = PackageKey::parse("parent/@scope/dep");
        assert_eq!(key.name(), "@scope/dep");
        assert_eq!(key.parent(), Some("parent".to_string()));
    }

    #[test]
    fn test_package_key_scoped_nested() {
        let key = PackageKey::parse("@scope/parent/dep");
        assert_eq!(
            key,
            PackageKey::ScopedNested {
                scope: "scope".to_string(),
                parent: "parent".to_string(),
                name: "dep".to_string()
            }
        );
        assert_eq!(key.name(), "dep");
        assert_eq!(key.to_string(), "@scope/parent/dep");
        assert_eq!(key.parent(), Some("@scope/parent".to_string()));

        let key = PackageKey::parse("@scope/workspace/parent/dep");
        assert_eq!(key.name(), "dep");
        assert_eq!(key.parent(), Some("@scope/workspace/parent".to_string()));

        let key = PackageKey::parse("@babel/core/@babel/traverse");
        assert_eq!(key.name(), "@babel/traverse");
        assert_eq!(key.parent(), Some("@babel/core".to_string()));
    }

    #[test]
    fn test_package_key_nested_under_scoped_package_child() {
        let key = PackageKey::parse("r/@s/b/c");
        assert_eq!(
            key,
            PackageKey::Nested {
                parent: "r/@s/b".to_string(),
                name: "c".to_string()
            }
        );
        assert_eq!(key.name(), "c");
        assert_eq!(key.parent(), Some("r/@s/b".to_string()));
        assert_eq!(key.to_string(), "r/@s/b/c");

        let key = PackageKey::parse("parent/@scope/a/b");
        assert_eq!(key.name(), "b");
        assert_eq!(key.parent(), Some("parent/@scope/a".to_string()));

        let key = PackageKey::parse("@scope/parent/@s/b/c");
        assert_eq!(key.name(), "c");
        assert_eq!(key.parent(), Some("@scope/parent/@s/b".to_string()));
        assert_eq!(key.to_string(), "@scope/parent/@s/b/c");
    }

    #[test]
    fn test_package_key_dealias() {
        let key = PackageKey::parse("workspace/package");
        assert_eq!(
            key.dealias(),
            Some(PackageKey::Simple("package".to_string()))
        );

        // For ScopedNested, the scope is part of the workspace name,
        // so dealiasing returns just the package name
        let key = PackageKey::parse("@scope/workspace/package");
        assert_eq!(
            key.dealias(),
            Some(PackageKey::Simple("package".to_string()))
        );

        let key = PackageKey::parse("simple");
        assert_eq!(key.dealias(), None);
    }

    #[test]
    fn test_package_key_workspace_prefixed() {
        let workspaces: std::collections::HashSet<String> =
            ["web".to_string(), "@repo/ui".to_string()]
                .into_iter()
                .collect();

        let key = PackageKey::parse("web/lodash");
        assert!(key.is_workspace_prefixed(&workspaces));

        let key = PackageKey::parse("@repo/ui/react");
        assert!(key.is_workspace_prefixed(&workspaces));

        let key = PackageKey::parse("other/package");
        assert!(!key.is_workspace_prefixed(&workspaces));

        let key = PackageKey::parse("lodash");
        assert!(!key.is_workspace_prefixed(&workspaces));
    }

    #[test]
    fn test_package_ident_registry() {
        let ident = PackageIdent::parse("react@18.0.0");
        assert_eq!(
            ident,
            PackageIdent::Registry {
                name: "react".to_string(),
                version: "18.0.0".to_string()
            }
        );
        assert_eq!(ident.name(), "react");
        assert_eq!(ident.version(), Some("18.0.0"));
        assert_eq!(ident.to_string(), "react@18.0.0");
    }

    #[test]
    fn test_package_ident_workspace() {
        let ident = PackageIdent::parse("@repo/ui@workspace:packages/ui");
        assert_eq!(
            ident,
            PackageIdent::Workspace {
                name: "@repo/ui".to_string(),
                path: "packages/ui".to_string()
            }
        );
        assert_eq!(ident.name(), "@repo/ui");
        assert!(ident.is_workspace());
        assert_eq!(ident.workspace_path(), Some("packages/ui"));
        assert_eq!(ident.to_string(), "@repo/ui@workspace:packages/ui");
    }

    #[test]
    fn test_package_ident_git() {
        let ident = PackageIdent::parse("pkg@git+https://github.com/user/repo");
        match ident {
            PackageIdent::Git { name, url, .. } => {
                assert_eq!(name, "pkg");
                assert_eq!(url, "git+https://github.com/user/repo");
            }
            _ => panic!("Expected Git ident"),
        }
    }

    #[test]
    fn test_package_ident_with_at_in_specifier() {
        let ident = PackageIdent::parse("my-pkg@git+ssh://git@github.com/org/repo.git#abc123");
        assert_eq!(
            ident,
            PackageIdent::Git {
                name: "my-pkg".to_string(),
                url: "git+ssh://git@github.com/org/repo.git#abc123".to_string(),
                rev: None
            }
        );

        let ident = PackageIdent::parse(
            "@scope/tar-pkg@https://registry.npmjs.org/@scope/tar-pkg/-/tar-pkg-1.0.0.tgz",
        );
        assert_eq!(
            ident,
            PackageIdent::Tarball {
                name: "@scope/tar-pkg".to_string(),
                url: "https://registry.npmjs.org/@scope/tar-pkg/-/tar-pkg-1.0.0.tgz".to_string()
            }
        );
    }

    #[test]
    fn test_package_ident_root() {
        let ident = PackageIdent::parse("some-package@root:");
        assert_eq!(
            ident,
            PackageIdent::Root {
                name: "some-package".to_string()
            }
        );
        assert_eq!(ident.name(), "some-package");
        assert!(ident.is_root());
        assert!(!ident.is_local_package());
    }

    #[test]
    fn test_package_ident_local_tarball() {
        let ident = PackageIdent::parse("bar@./vendor/bar-0.0.2.tgz");
        assert_eq!(
            ident,
            PackageIdent::Tarball {
                name: "bar".to_string(),
                url: "./vendor/bar-0.0.2.tgz".to_string()
            }
        );
        assert_eq!(ident.name(), "bar");
        assert!(ident.is_local_package());
        assert_eq!(ident.to_string(), "bar@./vendor/bar-0.0.2.tgz");

        let ident = PackageIdent::parse("@scope/baz@../baz.tar.gz");
        assert_eq!(ident.name(), "@scope/baz");
        assert!(ident.is_local_package());
    }

    #[test]
    fn test_package_ident_remote_tarball() {
        let ident = PackageIdent::parse("foo@https://example.com/foo-1.0.0.tgz");
        assert_eq!(
            ident,
            PackageIdent::Tarball {
                name: "foo".to_string(),
                url: "https://example.com/foo-1.0.0.tgz".to_string()
            }
        );
        assert!(ident.is_local_package());
    }

    #[test]
    fn test_version_spec_semver() {
        assert_eq!(
            VersionSpec::parse("^1.0.0"),
            VersionSpec::Semver("^1.0.0".to_string())
        );
        assert_eq!(
            VersionSpec::parse("~2.3.4"),
            VersionSpec::Semver("~2.3.4".to_string())
        );
        assert_eq!(
            VersionSpec::parse("1.0.0"),
            VersionSpec::Semver("1.0.0".to_string())
        );
    }

    #[test]
    fn test_version_spec_catalog() {
        let spec = VersionSpec::parse("catalog:");
        assert_eq!(spec, VersionSpec::Catalog { catalog: None });
        assert!(spec.is_catalog());
        assert_eq!(spec.catalog_name(), None);

        let spec = VersionSpec::parse("catalog:frontend");
        assert_eq!(
            spec,
            VersionSpec::Catalog {
                catalog: Some("frontend".to_string())
            }
        );
        assert_eq!(spec.catalog_name(), Some("frontend"));
    }

    #[test]
    fn test_version_spec_workspace() {
        let spec = VersionSpec::parse("packages/ui");
        assert_eq!(spec, VersionSpec::Workspace("packages/ui".to_string()));
        assert!(spec.is_workspace());
        assert_eq!(spec.workspace_path(), Some("packages/ui"));
    }

    #[test]
    fn test_version_spec_tag() {
        assert_eq!(
            VersionSpec::parse("latest"),
            VersionSpec::Tag("latest".to_string())
        );
        assert_eq!(
            VersionSpec::parse("next"),
            VersionSpec::Tag("next".to_string())
        );
    }
}
