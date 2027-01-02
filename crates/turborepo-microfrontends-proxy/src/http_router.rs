use std::{collections::HashMap, sync::Arc};

use turborepo_microfrontends::Config;

use crate::ports::validate_port;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteMatch {
    pub app_name: Arc<str>,
    pub port: u16,
    pub fallback: Option<Arc<str>>,
}

#[derive(Clone)]
pub struct Router {
    trie: TrieNode,
    apps: Vec<AppInfo>,
    default_app_idx: usize,
}

#[derive(Debug, Clone)]
struct AppInfo {
    app_name: Arc<str>,
    port: u16,
    fallback: Option<Arc<str>>,
}

#[derive(Clone, Default)]
struct TrieNode {
    exact_children: HashMap<Arc<str>, TrieNode>,
    param_child: Option<Box<TrieNode>>,
    excluded_param_children: Vec<(Vec<Arc<str>>, TrieNode)>,
    wildcard_match: Option<usize>,
    wildcard_plus_match: Option<usize>,
    terminal_match: Option<usize>,
}

#[derive(Debug, Clone)]
struct Route {
    app_name: String,
    port: u16,
    patterns: Vec<PathPattern>,
}

#[derive(Debug, Clone)]
struct PathPattern {
    segments: Vec<Segment>,
}

#[derive(Debug, Clone, PartialEq)]
enum Segment {
    Exact(Arc<str>),
    Param,
    ParamExcluding(Vec<Arc<str>>),
    Wildcard,
    WildcardPlus,
}

impl Router {
    pub fn new(config: &Config) -> Result<Self, String> {
        let mut routes = Vec::new();
        let mut default_app = None;
        let mut app_ports: HashMap<String, u16> = HashMap::new();

        for app in config.applications() {
            let app_name = app.application_name;
            let port = config.port(app_name).ok_or_else(|| {
                format!(
                    "No port configured for application '{app_name}'. Check your configuration \
                     file."
                )
            })?;

            validate_port(port)
                .map_err(|e| format!("Invalid port {port} for application '{app_name}': {e}"))?;

            app_ports.insert(app_name.to_string(), port);

            if let Some(routing) = config.routing(app_name) {
                let mut patterns = Vec::new();
                for path_group in routing {
                    let mut group_patterns = Vec::with_capacity(path_group.paths.len());
                    for path in &path_group.paths {
                        group_patterns.push(PathPattern::parse(path).map_err(|e| {
                            format!(
                                "Invalid routing pattern '{path}' for application '{app_name}': \
                                 {e}"
                            )
                        })?);
                    }
                    patterns.extend(group_patterns);
                }

                routes.push(Route {
                    app_name: app_name.to_string(),
                    port,
                    patterns,
                });
            } else if default_app.is_none() {
                default_app = Some((app_name.to_string(), port));
            }
        }

        let default_app = default_app.ok_or_else(|| {
            "No default application found. At least one application without routing configuration \
             is required."
                .to_string()
        })?;

        let mut apps = Vec::new();
        let mut trie = TrieNode::default();

        for route in routes {
            let app_idx = apps.len();
            let fallback = config
                .fallback(&route.app_name)
                .map(|s| Arc::from(s.to_string()));
            apps.push(AppInfo {
                app_name: Arc::from(route.app_name),
                port: route.port,
                fallback,
            });

            for pattern in route.patterns {
                trie.insert(&pattern.segments, app_idx);
            }
        }

        let default_app_idx = apps.len();
        let default_fallback = config
            .fallback(&default_app.0)
            .map(|s| Arc::from(s.to_string()));
        apps.push(AppInfo {
            app_name: Arc::from(default_app.0),
            port: default_app.1,
            fallback: default_fallback,
        });

        Ok(Self {
            trie,
            apps,
            default_app_idx,
        })
    }

    pub fn match_route(&self, path: &str) -> RouteMatch {
        let mut path = path;
        while let Some(stripped) = path.strip_prefix('/') {
            path = stripped;
        }
        while let Some(stripped) = path.strip_suffix('/') {
            path = stripped;
        }

        let app_idx = if path.is_empty() {
            self.trie.lookup(&[])
        } else {
            let mut segments = Vec::new();
            for segment in path.split('/') {
                if !segment.is_empty() {
                    segments.push(segment);
                }
            }
            self.trie.lookup(&segments)
        }
        .unwrap_or(self.default_app_idx);

        let app = &self.apps[app_idx];
        RouteMatch {
            app_name: app.app_name.clone(),
            port: app.port,
            fallback: app.fallback.clone(),
        }
    }
}

impl TrieNode {
    fn insert(&mut self, segments: &[Segment], app_idx: usize) {
        if segments.is_empty() {
            self.terminal_match = Some(app_idx);
            return;
        }

        match &segments[0] {
            Segment::Exact(name) => {
                let child = self.exact_children.entry(Arc::clone(name)).or_default();
                child.insert(&segments[1..], app_idx);
            }
            Segment::Param => {
                let child = self
                    .param_child
                    .get_or_insert_with(|| Box::new(TrieNode::default()));
                child.insert(&segments[1..], app_idx);
            }
            Segment::ParamExcluding(exclusions) => {
                if let Some((_, child)) = self
                    .excluded_param_children
                    .iter_mut()
                    .find(|(existing, _)| existing == exclusions)
                {
                    child.insert(&segments[1..], app_idx);
                } else {
                    let mut child = TrieNode::default();
                    child.insert(&segments[1..], app_idx);
                    self.excluded_param_children
                        .push((exclusions.clone(), child));
                }
            }
            Segment::Wildcard => {
                self.wildcard_match = Some(app_idx);
            }
            Segment::WildcardPlus => {
                self.wildcard_plus_match = Some(app_idx);
            }
        }
    }

    fn lookup(&self, segments: &[&str]) -> Option<usize> {
        if segments.is_empty() {
            return self.terminal_match.or(self.wildcard_match);
        }

        if let Some(child) = self.exact_children.get(segments[0])
            && let Some(app_idx) = child.lookup(&segments[1..])
        {
            return Some(app_idx);
        }

        for (exclusions, child) in &self.excluded_param_children {
            if !exclusions
                .iter()
                .any(|excluded| excluded.as_ref() == segments[0])
                && let Some(app_idx) = child.lookup(&segments[1..])
            {
                return Some(app_idx);
            }
        }

        if let Some(child) = &self.param_child
            && let Some(app_idx) = child.lookup(&segments[1..])
        {
            return Some(app_idx);
        }

        if let Some(app_idx) = self.wildcard_match.or(self.wildcard_plus_match) {
            return Some(app_idx);
        }

        None
    }
}

/// Validates a path expression according to the rules from https://github.com/pillarjs/path-to-regexp
fn validate_path_expression(path: &str) -> Result<(), String> {
    if path.contains('{') && !path.contains("\\{") {
        return Err(format!("Optional paths are not supported: {path}"));
    }

    let mut prev_char: Option<char> = None;
    for ch in path.chars() {
        if ch == '?' {
            let preceded_by_backslash = prev_char == Some('\\');
            let preceded_by_paren = prev_char == Some('(');
            if !preceded_by_backslash && !preceded_by_paren {
                return Err(format!("Optional paths are not supported: {path}"));
            }
        }
        prev_char = Some(ch);
    }

    for segment in path.split('/') {
        let mut colon_count = 0;
        let mut prev_char: Option<char> = None;
        for ch in segment.chars() {
            if ch == ':' {
                let escaped = prev_char == Some('\\');
                if !escaped {
                    colon_count += 1;
                }
            }
            prev_char = Some(ch);
        }
        if colon_count > 1 {
            return Err(format!(
                "Only one wildcard is allowed per path segment: {path}"
            ));
        }
    }

    Ok(())
}

fn unescape_regex_literal(literal: &str) -> String {
    let mut unescaped = literal.to_string();
    loop {
        let mut next = String::with_capacity(unescaped.len());
        let mut chars = unescaped.chars();
        let mut changed = false;
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                if let Some(escaped) = chars.next() {
                    next.push(escaped);
                    changed = true;
                } else {
                    next.push(ch);
                }
            } else {
                next.push(ch);
            }
        }
        unescaped = next;
        if !changed {
            return unescaped;
        }
    }
}

fn parse_negative_lookahead(param: &str) -> Option<Result<Vec<Arc<str>>, String>> {
    let (name, expression) = param.split_once("((?!")?;
    if name.is_empty() {
        return Some(Err(format!(
            "Parameter name cannot be empty in negative lookahead: {param}"
        )));
    }
    let Some(alternatives) = expression.strip_suffix(").*)") else {
        return Some(Err(format!(
            "Unsupported regular expression wildcard: {param}"
        )));
    };

    let exclusions = alternatives
        .split('|')
        .filter(|alternative| !alternative.is_empty())
        .map(|alternative| Arc::from(unescape_regex_literal(alternative)))
        .collect::<Vec<_>>();

    if exclusions.is_empty() {
        Some(Err(format!(
            "Negative lookahead must contain at least one exclusion: {param}"
        )))
    } else {
        Some(Ok(exclusions))
    }
}

impl PathPattern {
    fn parse(pattern: &str) -> Result<Self, String> {
        if pattern.is_empty() {
            return Err(
                "Routing pattern cannot be empty. Provide a valid path pattern like '/' or \
                 '/docs/:path*'"
                    .to_string(),
            );
        }

        validate_path_expression(pattern)?;

        let pattern = pattern.strip_prefix('/').unwrap_or(pattern);

        if pattern.is_empty() {
            return Ok(Self { segments: vec![] });
        }

        let mut segments = Vec::new();
        let parts: Vec<&str> = pattern.split('/').collect();

        for (idx, segment) in parts.iter().enumerate() {
            if segment.is_empty() {
                continue;
            }

            let is_last_segment = idx == parts.len() - 1;

            if let Some(param_name) = segment.strip_prefix(':') {
                if param_name.is_empty() {
                    return Err(
                        "Parameter name cannot be empty after ':'. Use a format like ':id' or \
                         ':path*'"
                            .to_string(),
                    );
                }

                if param_name.contains("((?!")
                    || (param_name.contains('(') && !param_name.contains("\\("))
                {
                    match parse_negative_lookahead(param_name) {
                        Some(Ok(exclusions)) => {
                            segments.push(Segment::ParamExcluding(exclusions));
                            continue;
                        }
                        Some(Err(error)) => return Err(error),
                        None => {
                            return Err(format!(
                                "Path {pattern} cannot use regular expression wildcards. Only \
                                 simple parameter names and negative lookaheads are supported \
                                 (e.g., ':id', ':path*', ':slug+', ':path((?!foo|bar).*)')"
                            ));
                        }
                    }
                }

                if param_name.ends_with('*') {
                    if !is_last_segment {
                        let clean_name = param_name.trim_end_matches('*');
                        return Err(format!(
                            "Modifier * is not allowed on wildcard :{clean_name} in {pattern}. \
                             Modifiers are only allowed in the last path component"
                        ));
                    }
                    segments.push(Segment::Wildcard);
                } else if param_name.ends_with('+') {
                    if !is_last_segment {
                        let clean_name = param_name.trim_end_matches('+');
                        return Err(format!(
                            "Modifier + is not allowed on wildcard :{clean_name} in {pattern}. \
                             Modifiers are only allowed in the last path component"
                        ));
                    }
                    segments.push(Segment::WildcardPlus);
                } else if param_name.ends_with('?') {
                    return Err(format!("Optional modifier ? is not supported: {pattern}"));
                } else {
                    segments.push(Segment::Param);
                }
            } else {
                segments.push(Segment::Exact(Arc::from(*segment)));
            }
        }

        Ok(Self { segments })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use proptest::prelude::*;

    use super::*;

    fn json_escape(s: &str) -> String {
        let mut out = String::with_capacity(s.len() + 2);
        out.push('"');
        for ch in s.chars() {
            match ch {
                '\\' => out.push_str("\\\\"),
                '"' => out.push_str("\\\""),
                _ => out.push(ch),
            }
        }
        out.push('"');
        out
    }

    struct AppSpec<'a> {
        name: &'a str,
        port: u16,
        fallback: Option<&'a str>,
        paths: Option<&'a [&'a str]>,
    }

    fn build_router(apps: &[AppSpec<'_>]) -> Result<Router, String> {
        let mut entries = Vec::with_capacity(apps.len());
        for app in apps {
            let fallback_field = app
                .fallback
                .map(|f| format!(r#", "fallback": {}"#, json_escape(f)))
                .unwrap_or_default();
            let routing_field = match app.paths {
                Some(paths) => {
                    let rendered = paths
                        .iter()
                        .map(|p| json_escape(p))
                        .collect::<Vec<_>>()
                        .join(", ");
                    format!(r#", "routing": [{{ "paths": [{rendered}] }}]"#)
                }
                None => String::new(),
            };
            entries.push(format!(
                r#"{}: {{ "development": {{ "local": {{ "port": {} }}{fallback_field} }}{routing_field} }}"#,
                json_escape(app.name),
                app.port,
            ));
        }

        let json = format!(r#"{{ "applications": {{ {} }} }}"#, entries.join(", "));
        let config = Config::from_str(&json, "test.json")
            .unwrap_or_else(|e| panic!("failed to parse synthetic config {json}: {e}"));
        Router::new(&config)
    }

    fn router_for_pattern(pattern: &str) -> Router {
        build_router(&[
            AppSpec {
                name: "default",
                port: 3000,
                fallback: None,
                paths: None,
            },
            AppSpec {
                name: "matched",
                port: 3001,
                fallback: None,
                paths: Some(&[pattern]),
            },
        ])
        .unwrap_or_else(|e| panic!("pattern {pattern:?} should build router: {e}"))
    }

    #[test]
    fn test_router_matches_exact_param_wildcard_and_normalized_paths() {
        let pattern_cases: &[(&str, &[&str], &[&str])] = &[
            ("/", &["/", "///"], &["/blog", "/foo"]),
            (
                "/blog",
                &["/blog", "/blog/", "//blog//"],
                &["/", "/blog/post", "/blogs", "/Blog"],
            ),
            (
                "/api/v1/users",
                &["/api/v1/users", "/api/v1/users/"],
                &[
                    "/api/v1/posts",
                    "/api/v1",
                    "/api/v1/users/123",
                    "/API/v1/users",
                ],
            ),
            (
                "/home/Foo",
                &["/home/Foo", "/home/Foo/"],
                &["/home/foo", "/Home/Foo"],
            ),
            ("/foo/bar$", &["/foo/bar$"], &["/foo/bar"]),
            ("/foo/bar&", &["/foo/bar&"], &["/foo/bar"]),
            ("/:path", &["/foo", "/bar", "/bar/"], &["/", "/bar/baz"]),
            (
                "/blog/:slug",
                &["/blog/hello", "/blog/world", "/blog/post/", "/blog/:slug"],
                &["/blog", "/blog/", "/blog/hello/world"],
            ),
            (
                "/:path/foo",
                &["/foo/foo", "/bar/foo"],
                &["/bar/foo/bar", "/foo"],
            ),
            (
                "/bar/:path/foo",
                &["/bar/foo/foo"],
                &["/bar/foo", "/bar/foo/bar", "/foo/foo/bar"],
            ),
            (
                "/foo/:bar/baz",
                &["/foo/bar/baz", "/foo/bar/baz/"],
                &["/foo/bar", "/foo/bar/baz/qux"],
            ),
            (
                "/api/:version/users/:id",
                &["/api/v1/users/123", "/api/v2/users/456"],
                &["/api/v1/users", "/api/v1/users/123/posts"],
            ),
            (
                "/:path/:path/:path",
                &["/foo/bar/foo"],
                &["/foo/bar/foo/bar", "/foo/bar", "/foo/bar/"],
            ),
            (
                "/foo/:path/:path/:path",
                &["/foo/bar/foo/bar"],
                &["/foo/bar/", "/foo/bar/foo/bar/foo"],
            ),
            ("/:path*", &["/", "/foo", "/foo/bar", "/foo/bar/foo"], &[]),
            (
                "/blog/:path*",
                &[
                    "/blog",
                    "/blog/",
                    "/blog/post",
                    "/blog/post/123",
                    "/blog/a/b/c/d",
                ],
                &["/", "/blogs", "/other"],
            ),
            ("/:path+", &["/foo", "/foo/bar", "/foo/bar/foo"], &["/"]),
            (
                "/api/:path+",
                &["/api/users", "/api/users/", "/api/users/123", "/api/bar$"],
                &["/api", "/api/", "/bar/users"],
            ),
            (
                "/:path/foo/:path*",
                &["/foo/foo/", "/foo/foo/bar/foo/bar"],
                &["/foo/bar/bar/foo/bar"],
            ),
            (
                "/:path/foo/:path+",
                &["/foo/foo/bar/foo/bar"],
                &["/foo/foo", "/foo/bar/bar/foo/bar"],
            ),
            (
                "/:path/foo/:path",
                &["/foo/foo/bar"],
                &["/foo/bar/bar/foo/bar", "/foo/foo/bar/foo/bar"],
            ),
            (
                "/foo/:path/:path/:path+",
                &["/foo/bar/foo/bar", "/foo/bar/foo/bar/foo"],
                &["/foo/bar/foo", "/foo/bar/foo/"],
            ),
        ];

        for &(pattern, should_match, should_not_match) in pattern_cases {
            let router = router_for_pattern(pattern);
            for path in should_match {
                let matched = router.match_route(path);
                assert_eq!(
                    matched.app_name.as_ref(),
                    "matched",
                    "pattern {pattern:?} should match {path:?}"
                );
                assert_eq!(matched.port, 3001);
            }
            for path in should_not_match {
                let matched = router.match_route(path);
                assert_eq!(
                    matched.app_name.as_ref(),
                    "default",
                    "pattern {pattern:?} should not match {path:?}"
                );
                assert_eq!(matched.port, 3000);
            }
        }

        // Literal ":bar" path must not match exact "/foo/bar".
        let literal_router = router_for_pattern("/foo/bar");
        assert_eq!(
            literal_router.match_route("/foo/:bar").app_name.as_ref(),
            "default"
        );

        // Multi-app router verifies app_name, port, and fallback propagation.
        let multi = build_router(&[
            AppSpec {
                name: "main",
                port: 3000,
                fallback: Some("main.example.com"),
                paths: None,
            },
            AppSpec {
                name: "api",
                port: 3001,
                fallback: None,
                paths: Some(&["/api/:path*", "/api/v1/:endpoint"]),
            },
            AppSpec {
                name: "blog",
                port: 3002,
                fallback: Some("blog.example.com"),
                paths: Some(&["/blog", "/blog/:path*"]),
            },
            AppSpec {
                name: "docs",
                port: 3003,
                fallback: Some("https://docs.example.com"),
                paths: Some(&["/docs", "/docs/:path*"]),
            },
        ])
        .unwrap();

        let multi_cases = [
            ("/", "main", 3000, Some("main.example.com")),
            ("/ws", "main", 3000, Some("main.example.com")),
            ("/other", "main", 3000, Some("main.example.com")),
            ("/api/ws", "api", 3001, None),
            ("/api/v1/users", "api", 3001, None),
            ("/blog", "blog", 3002, Some("blog.example.com")),
            ("/blog/post", "blog", 3002, Some("blog.example.com")),
            ("/docs", "docs", 3003, Some("https://docs.example.com")),
            (
                "/docs/api/reference",
                "docs",
                3003,
                Some("https://docs.example.com"),
            ),
        ];
        for (path, app, port, fallback) in multi_cases {
            let route = multi.match_route(path);
            assert_eq!(route.app_name.as_ref(), app, "path={path:?}");
            assert_eq!(route.port, port, "path={path:?}");
            assert_eq!(route.fallback.as_deref(), fallback, "path={path:?}");
        }
    }

    #[test]
    fn test_router_negative_lookahead_exclusions_and_escaped_literals() {
        let single = build_router(&[
            AppSpec {
                name: "marketing",
                port: 3000,
                fallback: None,
                paths: None,
            },
            AppSpec {
                name: "landers",
                port: 3001,
                fallback: None,
                paths: Some(&["/oss/:path((?!program-badge).*)/:path*"]),
            },
        ])
        .unwrap();
        assert_eq!(
            single.match_route("/oss/program-badge").app_name.as_ref(),
            "marketing"
        );
        for path in [
            "/oss/program-badge.svg",
            "/oss/program-badge-2026.svg",
            "/oss/project/readme",
        ] {
            assert_eq!(
                single.match_route(path).app_name.as_ref(),
                "landers",
                "path={path:?}"
            );
        }

        // Production MFE negative lookahead regression (#13496)
        let prod = build_router(&[
            AppSpec {
                name: "vercel-marketing",
                port: 3000,
                fallback: None,
                paths: None,
            },
            AppSpec {
                name: "vercel-landers",
                port: 3001,
                fallback: None,
                paths: Some(&[r"/oss/:path((?!program-badge\.svg|program-badge-).*)/:path*"]),
            },
        ])
        .unwrap();
        for excluded in ["/oss/program-badge.svg", "/oss/program-badge-"] {
            assert_eq!(
                prod.match_route(excluded).app_name.as_ref(),
                "vercel-marketing",
                "excluded={excluded:?}"
            );
        }
        for matched in [
            "/oss/program-badge-2026.svg",
            "/oss/project",
            "/oss/project/readme",
        ] {
            assert_eq!(
                prod.match_route(matched).app_name.as_ref(),
                "vercel-landers",
                "matched={matched:?}"
            );
        }

        // Escaped parentheses inside negative lookahead
        let escaped = router_for_pattern(r"/:path((?!hello-world|hello\(world\)).*)");
        assert_eq!(
            escaped.match_route("/hello-world").app_name.as_ref(),
            "default"
        );
        assert_eq!(
            escaped.match_route("/hello(world)").app_name.as_ref(),
            "default"
        );
        assert_eq!(escaped.match_route("/hello").app_name.as_ref(), "matched");
        assert_eq!(
            escaped.match_route("/hello-world-2").app_name.as_ref(),
            "matched"
        );
    }

    #[test]
    fn test_router_matching_precedence_and_backtracking() {
        // Exercises full precedence hierarchy and backtracking at a shared prefix:
        // Exact > ParamExcluding > Param > Wildcard (*) > WildcardPlus (+) > default
        let router = build_router(&[
            AppSpec {
                name: "default",
                port: 3000,
                fallback: None,
                paths: None,
            },
            AppSpec {
                name: "exact-leaf",
                port: 3001,
                fallback: None,
                paths: Some(&["/items/special"]),
            },
            AppSpec {
                name: "excluded-param",
                port: 3002,
                fallback: None,
                paths: Some(&["/items/:slug((?!blocked).*)"]),
            },
            AppSpec {
                name: "param-edit",
                port: 3003,
                fallback: None,
                paths: Some(&["/items/:slug/edit"]),
            },
            AppSpec {
                name: "param-single",
                port: 3004,
                fallback: None,
                paths: Some(&["/items/:slug"]),
            },
            AppSpec {
                name: "wildcard-star",
                port: 3005,
                fallback: None,
                paths: Some(&["/items/:path*"]),
            },
            AppSpec {
                name: "plus-only",
                port: 3006,
                fallback: None,
                paths: Some(&["/plus/:path+"]),
            },
            AppSpec {
                name: "both-star",
                port: 3007,
                fallback: None,
                paths: Some(&["/both/:path*"]),
            },
            AppSpec {
                name: "both-plus",
                port: 3008,
                fallback: None,
                paths: Some(&["/both/:path+"]),
            },
            AppSpec {
                name: "exact-root",
                port: 3009,
                fallback: None,
                paths: Some(&["/both"]),
            },
        ])
        .unwrap();

        let cases = [
            // Exact beats excluded-param, param, and wildcard.
            ("/items/special", "exact-leaf"),
            // Exact child "special" has no "/edit" child -> backtracks to param-edit.
            ("/items/special/edit", "param-edit"),
            // Exact child "special" and param-edit fail on "/other" -> backtracks to wildcard.
            ("/items/special/other", "wildcard-star"),
            // Non-excluded segment matches ParamExcluding over Param and Wildcard.
            ("/items/normal", "excluded-param"),
            // Excluded segment skips ParamExcluding and falls through to Param.
            ("/items/blocked", "param-single"),
            // Excluded segment with "/edit" falls through to param-edit.
            ("/items/blocked/edit", "param-edit"),
            // Zero segments after "/items" hits wildcard-star.
            ("/items", "wildcard-star"),
            // WildcardPlus requires at least one segment.
            ("/plus", "default"),
            ("/plus/one", "plus-only"),
            ("/plus/one/two", "plus-only"),
            // Exact terminal beats wildcard-star at zero trailing segments.
            ("/both", "exact-root"),
            // Wildcard (*) takes precedence over WildcardPlus (+) at the same node.
            ("/both/sub", "both-star"),
            // Unmatched prefix falls back to default.
            ("/unmatched/path", "default"),
        ];

        for (path, expected_app) in cases {
            assert_eq!(
                router.match_route(path).app_name.as_ref(),
                expected_app,
                "path={path:?}"
            );
        }
    }

    #[test]
    fn test_router_rejects_invalid_patterns_ports_and_missing_default() {
        let invalid_patterns = [
            ("", "cannot be empty"),
            ("/api/:", "Parameter name cannot be empty"),
            ("/foo{bar}", "Optional paths are not supported"),
            ("/api{test}", "Optional paths are not supported"),
            ("/foo?", "Optional paths are not supported"),
            ("/:path?", "not supported"),
            ("/foo/:a:b", "Only one wildcard is allowed per path segment"),
            ("/:lang(en|es|de)/blog", "regular expression"),
            (
                "/:path*/foo",
                "Modifiers are only allowed in the last path component",
            ),
            (
                "/:path+/foo",
                "Modifiers are only allowed in the last path component",
            ),
            (
                "/:((?!foo).*)",
                "Parameter name cannot be empty in negative lookahead",
            ),
            ("/:path((?!foo))", "Unsupported regular expression wildcard"),
            (
                "/:path((?!).*)",
                "Negative lookahead must contain at least one exclusion",
            ),
        ];

        for (pattern, expected_err) in invalid_patterns {
            let err = build_router(&[
                AppSpec {
                    name: "web",
                    port: 3000,
                    fallback: None,
                    paths: None,
                },
                AppSpec {
                    name: "api",
                    port: 3001,
                    fallback: None,
                    paths: Some(&[pattern]),
                },
            ])
            .err()
            .unwrap_or_else(|| panic!("expected pattern {pattern:?} to fail"));
            assert!(
                err.contains(expected_err),
                "pattern {pattern:?}: expected {expected_err:?} in {err:?}"
            );
        }

        let invalid_ports = [
            (22u16, "blocked for security reasons"),
            (3306, "blocked for security reasons"),
            (1000, "outside the allowed range"),
            (10000, "outside the allowed range"),
        ];
        for (port, expected_err) in invalid_ports {
            let err = build_router(&[AppSpec {
                name: "web",
                port,
                fallback: None,
                paths: None,
            }])
            .err()
            .unwrap_or_else(|| panic!("expected port {port} to fail"));
            assert!(
                err.contains(expected_err) && err.contains(&format!("Invalid port {port}")),
                "port {port}: expected {expected_err:?} in {err:?}"
            );
        }

        let missing_default_err = build_router(&[AppSpec {
            name: "web",
            port: 3000,
            fallback: None,
            paths: Some(&["/web/:path*"]),
        }])
        .err()
        .expect("missing default application must fail");
        assert!(missing_default_err.contains("No default application found"));
    }

    #[derive(Debug, Clone, PartialEq, Eq, Hash)]
    enum SpecSeg {
        Exact(&'static str),
        ParamExcluding(Vec<&'static str>),
        Param,
        Wildcard,
        WildcardPlus,
    }

    impl SpecSeg {
        fn render(&self) -> String {
            match self {
                Self::Exact(s) => (*s).to_string(),
                Self::ParamExcluding(excls) => format!(":p((?!{}).*)", excls.join("|")),
                Self::Param => ":p".to_string(),
                Self::Wildcard => ":path*".to_string(),
                Self::WildcardPlus => ":path+".to_string(),
            }
        }
    }

    fn render_spec_pattern(segs: &[SpecSeg]) -> String {
        if segs.is_empty() {
            "/".to_string()
        } else {
            format!(
                "/{}",
                segs.iter()
                    .map(SpecSeg::render)
                    .collect::<Vec<_>>()
                    .join("/")
            )
        }
    }

    /// Independent precedence oracle for `Router::match_route`: computes each
    /// matching pattern's lexicographical priority rank without using
    /// `TrieNode`.
    fn oracle_match<'a>(
        patterns: &'a [(Vec<SpecSeg>, String)],
        path_segments: &[&str],
        default_app: &'a str,
    ) -> &'a str {
        // Record first-seen insertion order of exclusion lists per prefix so
        // multiple ParamExcluding branches at the same depth match registration order.
        let mut excl_order: HashMap<Vec<SpecSeg>, Vec<Vec<&'static str>>> = HashMap::new();
        for (pat, _) in patterns {
            for idx in 0..pat.len() {
                if let SpecSeg::ParamExcluding(excls) = &pat[idx] {
                    let list = excl_order.entry(pat[..idx].to_vec()).or_default();
                    if !list.contains(excls) {
                        list.push(excls.clone());
                    }
                }
            }
        }

        let mut best: Option<(Vec<usize>, usize, &str)> = None;

        for (insert_idx, (pat, app)) in patterns.iter().enumerate() {
            let mut ranks = Vec::with_capacity(path_segments.len() + 1);
            let mut matched = true;
            let mut p_idx = 0;

            for &seg in path_segments {
                let Some(p_seg) = pat.get(p_idx) else {
                    matched = false;
                    break;
                };
                match p_seg {
                    SpecSeg::Exact(expected) if *expected == seg => {
                        ranks.push(0);
                        p_idx += 1;
                    }
                    SpecSeg::ParamExcluding(excls) if !excls.contains(&seg) => {
                        let order = excl_order[&pat[..p_idx]]
                            .iter()
                            .position(|e| e == excls)
                            .unwrap();
                        ranks.push(1 + order);
                        p_idx += 1;
                    }
                    SpecSeg::Param => {
                        ranks.push(100);
                        p_idx += 1;
                    }
                    SpecSeg::Wildcard => {
                        ranks.push(200);
                        p_idx = pat.len();
                        break;
                    }
                    SpecSeg::WildcardPlus => {
                        ranks.push(201);
                        p_idx = pat.len();
                        break;
                    }
                    _ => {
                        matched = false;
                        break;
                    }
                }
            }

            if !matched {
                continue;
            }

            if p_idx == pat.len() {
                // Terminal match (or already terminated by Wildcard/WildcardPlus).
                if !matches!(ranks.last(), Some(&200 | &201)) {
                    ranks.push(0);
                }
            } else if p_idx + 1 == pat.len() && pat[p_idx] == SpecSeg::Wildcard {
                ranks.push(1);
            } else {
                continue;
            }

            let replace = match &best {
                None => true,
                Some((best_ranks, best_idx, _)) => {
                    ranks < *best_ranks || (ranks == *best_ranks && insert_idx > *best_idx)
                }
            };
            if replace {
                best = Some((ranks, insert_idx, app.as_str()));
            }
        }

        best.map(|(_, _, app)| app).unwrap_or(default_app)
    }

    const TOKENS: &[&str] = &["a", "b", "c", "d"];

    fn arb_non_terminal_seg() -> impl Strategy<Value = SpecSeg> {
        prop_oneof![
            4 => proptest::sample::select(TOKENS).prop_map(SpecSeg::Exact),
            2 => Just(SpecSeg::Param),
            2 => prop::collection::btree_set(proptest::sample::select(TOKENS), 1..=2)
                .prop_map(|set| SpecSeg::ParamExcluding(set.into_iter().collect())),
        ]
    }

    fn arb_pattern() -> impl Strategy<Value = Vec<SpecSeg>> {
        (
            prop::collection::vec(arb_non_terminal_seg(), 0..=2),
            prop_oneof![
                3 => Just(None),
                2 => Just(Some(SpecSeg::Wildcard)),
                2 => Just(Some(SpecSeg::WildcardPlus)),
                2 => arb_non_terminal_seg().prop_map(Some),
            ],
        )
            .prop_map(|(mut prefix, tail)| {
                if let Some(t) = tail {
                    prefix.push(t);
                }
                prefix
            })
    }

    fn arb_path_segments() -> impl Strategy<Value = Vec<&'static str>> {
        prop::collection::vec(proptest::sample::select(TOKENS), 0..=4)
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]

        #[test]
        fn proptest_router_precedence_and_slash_normalization(
            raw_patterns in prop::collection::vec(arb_pattern(), 1..=6),
            queries in prop::collection::vec(
                (arb_path_segments(), 0usize..=3, 0usize..=3, any::<bool>()),
                1..=8
            ),
        ) {
            // Assign each synthetic pattern to a distinct alphabetically ordered app
            // so BTreeMap iteration order in Config matches our pattern slice order.
            let mut apps = Vec::with_capacity(raw_patterns.len() + 1);
            let mut rendered_patterns = Vec::with_capacity(raw_patterns.len());
            let mut expected_patterns = Vec::with_capacity(raw_patterns.len());
            let mut expected_ports: HashMap<String, u16> = HashMap::new();

            for (i, segs) in raw_patterns.into_iter().enumerate() {
                let app_name = format!("app-{i:02}");
                let port = 3001 + i as u16;
                expected_ports.insert(app_name.clone(), port);
                rendered_patterns.push((app_name.clone(), port, render_spec_pattern(&segs)));
                expected_patterns.push((segs, app_name));
            }
            expected_ports.insert("zz-default".to_string(), 3000);

            let path_refs: Vec<[&str; 1]> = rendered_patterns
                .iter()
                .map(|(_, _, p)| [p.as_str()])
                .collect();
            for ((name, port, _), paths) in rendered_patterns.iter().zip(path_refs.iter()) {
                apps.push(AppSpec {
                    name: name.as_str(),
                    port: *port,
                    fallback: None,
                    paths: Some(paths.as_slice()),
                });
            }
            apps.push(AppSpec {
                name: "zz-default",
                port: 3000,
                fallback: Some("default.example.com"),
                paths: None,
            });

            let router = build_router(&apps).expect("synthetic patterns are valid");

            for (segs, leading_slashes, trailing_slashes, double_internal) in queries {
                let canonical = if segs.is_empty() {
                    "/".to_string()
                } else {
                    format!("/{}", segs.join("/"))
                };
                let sep = if double_internal { "//" } else { "/" };
                let noisy = format!(
                    "{}{}{}",
                    "/".repeat(leading_slashes),
                    segs.join(sep),
                    "/".repeat(trailing_slashes)
                );

                let expected_app = oracle_match(&expected_patterns, &segs, "zz-default");
                let canonical_match = router.match_route(&canonical);
                let noisy_match = router.match_route(&noisy);

                prop_assert_eq!(canonical_match.app_name.as_ref(), expected_app);
                prop_assert_eq!(canonical_match.port, expected_ports[expected_app]);
                prop_assert_eq!(noisy_match, canonical_match);
            }
        }
    }
}
