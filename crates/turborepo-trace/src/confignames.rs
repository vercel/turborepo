use oxc_allocator::Allocator;
use oxc_ast::{
    AstKind,
    ast::{
        Expression, IdentifierReference, PropertyKey, PropertyKind, StringLiteral,
        VariableDeclarator,
    },
};
use oxc_ast_visit::{Visit, walk};
use oxc_parser::Parser;
use oxc_span::{GetSpan, SourceType, Span};

use crate::configdiff::{Named, mention_at};

pub(crate) fn enabled() -> bool {
    turborepo_trace_core::debug::var_os("CONFIG_NAMES").is_none_or(|v| v != "0")
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum Tool {
    Next,
    Jest,
    Vite,
}

impl Tool {
    pub(crate) fn of(file: &str) -> Option<Tool> {
        let code = |f: &str, stem: &str| {
            f.strip_prefix(stem).is_some_and(|ext| {
                matches!(
                    ext,
                    "js" | "mjs" | "cjs" | "ts" | "mts" | "cts" | "json" | "jsx" | "tsx"
                )
            })
        };
        if code(file, "next.config.") {
            Some(Tool::Next)
        } else if code(file, "jest.config.") {
            Some(Tool::Jest)
        } else if code(file, "vitest.config.")
            || code(file, "vite.config.")
            || code(file, "vitest.workspace.")
        {
            Some(Tool::Vite)
        } else {
            None
        }
    }

    fn importer_fields(self) -> &'static [&'static str] {
        match self {
            Tool::Next => &[
                "transpilePackages.[]",
                "serverExternalPackages.[]",
                "experimental.serverComponentsExternalPackages.[]",
                "experimental.optimizePackageImports.[]",
                "modularizeImports.{}",
                "modularizeImports.*.transform",
            ],
            Tool::Jest => &["transformIgnorePatterns.[]"],
            Tool::Vite => &[
                "test.deps.inline.[]",
                "test.server.deps.inline.[]",
                "test.server.deps.external.[]",
                "test.deps.optimizer.web.include.[]",
                "test.deps.optimizer.web.exclude.[]",
                "test.deps.optimizer.ssr.include.[]",
                "test.deps.optimizer.ssr.exclude.[]",
                "optimizeDeps.include.[]",
                "optimizeDeps.exclude.[]",
                "ssr.noExternal.[]",
                "ssr.external.[]",
            ],
        }
    }

    fn project_prefixes(self) -> &'static [&'static str] {
        match self {
            Tool::Next => &[],
            Tool::Jest => &["projects.[]."],
            Tool::Vite => &["test.projects.[].", "projects.[]."],
        }
    }

    fn importers(self, field: &str) -> bool {
        let is = |field: &str| {
            self.importer_fields().iter().any(|f| {
                let (mut a, mut b) = (f.split('.'), field.split('.'));
                loop {
                    match (a.next(), b.next()) {
                        (None, None) => return true,
                        (Some(x), Some(y)) if x == y || (x == "*" && !matches!(y, "[]" | "{}")) => {
                        }
                        _ => return false,
                    }
                }
            })
        };
        is(field)
            || self
                .project_prefixes()
                .iter()
                .any(|p| field.strip_prefix(p).is_some_and(is))
    }
}

enum Place {
    Import,
    Field(String),
    Other(String),
    Binding(String),
}

fn place(ancestors: &[AstKind<'_>], lit: Span, list: bool) -> Place {
    let mut path: Vec<&str> = if list { vec!["[]"] } else { Vec::new() };
    let mut child = lit;
    let mut broken = false;
    let mut spread = false;
    for (i, kind) in ancestors.iter().rev().enumerate() {
        if matches!(
            kind,
            AstKind::StringLiteral(_) | AstKind::IdentifierReference(_)
        ) && kind.span() == lit
        {
            continue;
        }
        let list = path.last() == Some(&"[]");
        let _ = i;
        match kind {
            AstKind::ParenthesizedExpression(_)
            | AstKind::TSAsExpression(_)
            | AstKind::TSSatisfiesExpression(_)
            | AstKind::TSNonNullExpression(_)
            | AstKind::TSTypeAssertion(_)
            | AstKind::ObjectExpression(_) => {}
            AstKind::ArrayExpression(_) if spread => spread = false,
            AstKind::ArrayExpression(_) => path.push("[]"),
            AstKind::SpreadElement(_) if list && !spread => spread = true,
            AstKind::TemplateLiteral(_) if list => spread = true,
            AstKind::VariableDeclarator(d)
                if list
                    && path.len() == 1
                    && d.init.as_ref().is_some_and(|x| x.span() == child)
                    && ancestors.iter().rev().nth(i + 1).is_some_and(
                        |k| matches!(k, AstKind::VariableDeclaration(v) if v.kind.is_const()),
                    ) =>
            {
                let exported = ancestors
                    .iter()
                    .rev()
                    .skip(i + 1)
                    .any(|k| matches!(k, AstKind::ExportDeclaration(_)));
                return match d.id.get_identifier_name() {
                    Some(name) if !exported => Place::Binding(name.to_string()),
                    _ => Place::Other("[]".to_owned()),
                };
            }
            AstKind::ConditionalExpression(c) if list && c.test.span() != child => {}
            AstKind::LogicalExpression(_) if list => {}
            AstKind::StaticMemberExpression(m)
                if list
                    && m.object.span() == child
                    && matches!(m.property.name.as_str(), "concat" | "filter" | "join") => {}
            AstKind::CallExpression(c)
                if list
                    && matches!(&c.callee, Expression::StaticMemberExpression(m)
                        if (c.callee.span() == child
                            && matches!(m.property.name.as_str(), "concat" | "filter" | "join"))
                            || (m.property.name == "concat"
                                && c.arguments.iter().any(|a| a.span() == child))) =>
            {
                if matches!(&c.callee, Expression::StaticMemberExpression(m)
                    if c.callee.span() == child && m.property.name == "join")
                {
                    spread = true;
                }
            }
            AstKind::ObjectProperty(pr) => {
                let key = pr.key.span();
                let is_key = key.start <= child.start && child.end <= key.end;
                if pr.computed || pr.kind != PropertyKind::Init || pr.method {
                    broken = true;
                    break;
                }
                if is_key {
                    path.push("{}");
                } else {
                    match &pr.key {
                        PropertyKey::StaticIdentifier(k) => path.push(k.name.as_str()),
                        PropertyKey::StringLiteral(k) => match k.value.as_str() {
                            Some(k) => path.push(k),
                            None => {
                                broken = true;
                                break;
                            }
                        },
                        _ => {
                            broken = true;
                            break;
                        }
                    }
                }
            }
            AstKind::ImportDeclaration(_)
            | AstKind::ExportAllDeclaration(_)
            | AstKind::ExportFromDeclaration(_)
            | AstKind::ImportExpression(_)
                if path.is_empty() =>
            {
                return Place::Import;
            }
            AstKind::CallExpression(c) if path.is_empty() => {
                let require = matches!(&c.callee, Expression::Identifier(i) if i.name == "require");
                let first = c.arguments.first().is_some_and(|a| a.span() == child);
                if require && first && c.arguments.len() == 1 {
                    return Place::Import;
                }
                break;
            }
            _ => break,
        }
        child = kind.span();
    }
    path.reverse();
    let named = path.iter().any(|s| !matches!(*s, "[]" | "{}"));
    if broken || spread || !named {
        return Place::Other(path.join("."));
    }
    Place::Field(path.join("."))
}

struct Finder<'a, 'o> {
    stack: Vec<AstKind<'a>>,
    offsets: &'o [usize],
    found: Vec<(usize, Place)>,
    uses: Vec<(String, Place)>,
    declared: Vec<String>,
    eval: bool,
}

impl<'a> Visit<'a> for Finder<'a, '_> {
    fn enter_node(&mut self, kind: AstKind<'a>) {
        self.stack.push(kind);
    }

    fn leave_node(&mut self, _: AstKind<'a>) {
        self.stack.pop();
    }

    fn visit_string_literal(&mut self, it: &StringLiteral<'a>) {
        let (a, b) = (it.span.start as usize, it.span.end as usize);
        let from = self.offsets.partition_point(|&o| o < a);
        for &o in self.offsets[from..].iter().take_while(|&&o| o < b) {
            self.found.push((o, place(&self.stack, it.span, false)));
        }
    }

    fn visit_identifier_reference(&mut self, it: &IdentifierReference<'a>) {
        self.eval |= it.name == "eval";
        self.uses
            .push((it.name.to_string(), place(&self.stack, it.span, true)));
    }

    fn visit_variable_declarator(&mut self, it: &VariableDeclarator<'a>) {
        if let Some(name) = it.id.get_identifier_name() {
            self.declared.push(name.to_string());
        }
        walk::walk_variable_declarator(self, it);
    }
}

pub(crate) fn named(tool: Tool, file: &str, src: &[u8], needles: &[&str], links: bool) -> Named {
    let whole = |why: &str| Named::Readers(vec![why.to_owned()]);
    let Ok(text) = std::str::from_utf8(src) else {
        return whole("not UTF-8");
    };
    let mut offsets: Vec<usize> = Vec::new();
    for n in needles {
        let mut from = 0;
        while let Some(at) = mention_at(src, n, from) {
            offsets.push(at);
            from = at + 1;
        }
    }
    offsets.sort_unstable();
    offsets.dedup();
    let json = file.ends_with(".json");
    let (code, shift) = if json {
        (std::borrow::Cow::Owned(format!("({text}\n)")), 1usize)
    } else {
        (std::borrow::Cow::Borrowed(text), 0)
    };
    let st = if json {
        SourceType::mjs()
    } else {
        match SourceType::from_path(file) {
            Ok(st) => st,
            Err(_) => return whole("not a JS or TS file"),
        }
    };
    let alloc = Allocator::default();
    let ret = Parser::new(&alloc, &code, st).parse();
    if ret.fatal_error || !ret.diagnostics.is_empty() || ret.is_flow_language {
        return whole("the file does not parse");
    }
    let comments: Vec<(usize, usize)> = ret
        .program
        .comments
        .iter()
        .map(|c| (c.span.start as usize, c.span.end as usize))
        .collect();
    let shifted: Vec<usize> = offsets.iter().map(|o| o + shift).collect();
    let mut finder = Finder {
        stack: Vec::new(),
        offsets: &shifted,
        found: Vec::new(),
        uses: Vec::new(),
        declared: Vec::new(),
        eval: false,
    };
    finder.visit_program(&ret.program);
    let mut importers: Vec<String> = Vec::new();
    let mut readers: Vec<String> = Vec::new();
    for &at in &shifted {
        if comments.iter().any(|&(a, b)| a <= at && at < b) {
            continue;
        }
        let Some(i) = finder.found.iter().position(|(o, _)| *o == at) else {
            if !readers.iter().any(|r| r == "outside a string") {
                readers.push("outside a string".to_owned());
            }
            continue;
        };
        let found = match finder.found.swap_remove(i).1 {
            Place::Binding(name) => {
                let uses: Vec<&Place> = finder
                    .uses
                    .iter()
                    .filter(|(n, _)| *n == name)
                    .map(|(_, p)| p)
                    .collect();
                let once =
                    finder.declared.iter().filter(|n| **n == name).count() == 1 && !finder.eval;
                let fields: Vec<&String> = uses
                    .iter()
                    .filter_map(|p| match p {
                        Place::Field(f) if tool.importers(f) => Some(f),
                        _ => None,
                    })
                    .collect();
                if once && fields.len() == uses.len() {
                    for f in fields {
                        let what = f.replace(".[]", "[]").replace(".{}", ".<package>");
                        let what = format!("{what} (through the variable {name})");
                        if !importers.contains(&what) {
                            importers.push(what);
                        }
                    }
                    continue;
                }
                Place::Other(format!("the variable {name}"))
            }
            p => p,
        };
        let (list, what) = match found {
            Place::Binding(name) => (&mut readers, format!("the variable {name}")),
            Place::Import if links => continue,
            Place::Import => (
                &mut readers,
                "an import the graph has no edge for".to_owned(),
            ),
            Place::Field(f) if tool.importers(&f) => (&mut importers, f),
            Place::Field(f) => (&mut readers, f),
            Place::Other(f) if f.is_empty() => (&mut readers, "outside a field".to_owned()),
            Place::Other(f) => (&mut readers, f),
        };
        let what = what.replace(".[]", "[]").replace(".{}", ".<package>");
        if !list.contains(&what) {
            list.push(what);
        }
    }
    if readers.is_empty() {
        Named::Importers(importers)
    } else {
        Named::Readers(readers)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn next(src: &str, name: &str) -> Named {
        named(
            Tool::Next,
            "next.config.mjs",
            src.as_bytes(),
            &[name],
            false,
        )
    }

    fn importers(fields: &[&str]) -> Named {
        Named::Importers(fields.iter().map(|s| (*s).to_owned()).collect())
    }

    fn readers(fields: &[&str]) -> Named {
        Named::Readers(fields.iter().map(|s| (*s).to_owned()).collect())
    }

    const WRAPPED: &str = r#"
import path from 'node:path';
import { withPlugin } from 'plugin/next';
import { withOther } from '@acme/other';

const isLocal = process.env.NODE_ENV !== 'production';

const nextConfig = {
  reactStrictMode: true,
  transpilePackages:
    // compiled from source
    [
      '@acme/ui',
      '@acme/shared-ui',
      'md-render',
    ]
      .concat(
        isLocal
          ? []
          : // release builds only
            [
              'prod-only',
              ...(process.env.EXTRA ? ['extra-lib'] : []),
            ],
      )
      .filter(Boolean),
  serverExternalPackages: ['@acme/native'],
  experimental: {
    optimizePackageImports: ['@acme/icons', 'date-lib'],
    serverComponentsExternalPackages: ['legacy-native'],
    swcPlugins: [['swc-plugin-x', { mode: 'a' }]],
  },
  modularizeImports: {
    'lodash-lib': { transform: 'lodash-lib/{{member}}' },
  },
  images: { loaderFile: 'loader-pkg/next' },
  async rewrites() {
    return [{ source: '/a', destination: 'https://routed-pkg.example/a' }];
  },
};
Object.assign(nextConfig.experimental, { optimizePackageImports: ['late-lib'] });

let config = withOther(withPlugin(nextConfig));
if (process.env.INSPECTOR !== 'off') {
  config = require('inspector-pkg/next')()(config);
}
export default config;
"#;

    #[test]
    fn next_fields_that_only_importers_consume() {
        assert_eq!(
            next(WRAPPED, "@acme/shared-ui"),
            importers(&["transpilePackages[]"])
        );
        assert_eq!(
            next(WRAPPED, "md-render"),
            importers(&["transpilePackages[]"])
        );
        assert_eq!(
            next(WRAPPED, "prod-only"),
            importers(&["transpilePackages[]"])
        );
        assert_eq!(
            next(WRAPPED, "extra-lib"),
            importers(&["transpilePackages[]"])
        );
        assert_eq!(
            next(WRAPPED, "@acme/native"),
            importers(&["serverExternalPackages[]"])
        );
        assert_eq!(
            next(WRAPPED, "date-lib"),
            importers(&["experimental.optimizePackageImports[]"])
        );
        assert_eq!(
            next(WRAPPED, "legacy-native"),
            importers(&["experimental.serverComponentsExternalPackages[]"])
        );
        assert_eq!(
            next(WRAPPED, "lodash-lib"),
            importers(&[
                "modularizeImports.<package>",
                "modularizeImports.lodash-lib.transform"
            ])
        );
    }

    #[test]
    fn every_other_position_is_read_by_the_tool() {
        assert_eq!(
            next(WRAPPED, "swc-plugin-x"),
            readers(&["experimental.swcPlugins[][]"])
        );
        assert_eq!(next(WRAPPED, "loader-pkg"), readers(&["images.loaderFile"]));
        assert_eq!(
            next(WRAPPED, "late-lib"),
            readers(&["optimizePackageImports[]"])
        );
        for src in [
            "const list = ['pkg'];\nconsole.log(list);\nexport default { transpilePackages: list \
             };",
            "const list = ['pkg'];\nexport default { transpilePackages: list, env: { L: \
             list.join() } };",
            "export const list = ['pkg'];\nexport default { transpilePackages: list };",
            "const list = ['pkg'];\n{ const list = []; }\nexport default { transpilePackages: \
             list };",
            "let list = ['pkg'];\nexport default { transpilePackages: list };",
            "const list = ['pkg'];\nconst other = list;\nexport default { transpilePackages: \
             other };",
            "const list = ['pkg'];\nexport default { images: { domains: list } };",
            "export default { transpilePackages: [...base, `pkg`] };",
            "export default { transpilePackages: [flag ? 'pkg' : 'other'] };",
            "export default { transpilePackages: ['a'].map((x) => x + 'pkg') };",
            "export default { transpilePackages: ['pkg'].map(fix) };",
            "export default { transpilePackages: ['pkg'].join(',') };",
            "export default { transpilePackages: other.concat('pkg') };",
            "export default { transpilePackages: ['pkg' === name ? 'a' : 'b'] };",
            "export default { transpilePackages: [['pkg'] ? 'a' : 'b'] };",
            "export default { transpilePackages: load(['pkg']) };",
            "export default { transpilePackages: [...load(['pkg'])] };",
            "export default { transpilePackages: (['pkg'].length ? [] : []) };",
            "export default { x: [...['pkg']].concat };",
            "export default { transpilePackages: [name('pkg')] };",
            "export default { ['transpilePackages']: ['pkg'] };",
            "export default { get transpilePackages() { return ['pkg']; } };",
            "export default { webpack(config) { config.externals.push('pkg'); return config; } };",
            "export default withTM(['pkg'])({});",
            "export default { transpilePackages: ['pkg' };",
        ] {
            assert!(
                matches!(next(src, "pkg"), Named::Readers(_)),
                "{src}: {:?}",
                next(src, "pkg")
            );
        }
        for src in [
            "export default { transpilePackages: ['pkg'].concat(more) };",
            "export default { transpilePackages: base.concat(['pkg']) };",
            "export default { transpilePackages: [...base, ...['pkg']] };",
            "export default { transpilePackages: flag ? ['pkg'] : [] };",
            "export default { transpilePackages: (flag && ['pkg']) || [] };",
            "export default { transpilePackages: ['pkg', flag && 'x'].filter(Boolean) };",
            "export default { transpilePackages: [...(flag ? ['pkg'] : [])] };",
        ] {
            assert_eq!(
                next(src, "pkg"),
                importers(&["transpilePackages[]"]),
                "{src}"
            );
        }
        for src in [
            "const list = ['pkg'];\nexport default { transpilePackages: list };",
            "const list = ['pkg', 'other'];\nexport default withX({ transpilePackages: [...list, \
             'more'] });",
            "const list = ['pkg'].concat(extra);\nconst nextConfig = { transpilePackages: flag ? \
             list : [] };\nexport default nextConfig;",
        ] {
            assert_eq!(
                next(src, "pkg"),
                importers(&["transpilePackages[] (through the variable list)"]),
                "{src}"
            );
        }
        assert_eq!(
            next(
                "const csp = \"script-src 'unsafe-eval'\";\nconst list = ['pkg'];\nexport default \
                 { transpilePackages: list };",
                "pkg"
            ),
            importers(&["transpilePackages[] (through the variable list)"])
        );
        assert!(matches!(
            next(
                "const list = ['pkg'];\neval('list.push(1)');\nexport default { \
                 transpilePackages: list };",
                "pkg"
            ),
            Named::Readers(_)
        ));
        assert_eq!(
            next("const list = ['pkg'];\nexport default {};", "pkg"),
            importers(&[])
        );
        let ts = "export default { transpilePackages: (['pkg'] as string[]).concat(more) } \
                  satisfies Config;";
        assert_eq!(
            named(Tool::Next, "next.config.ts", ts.as_bytes(), &["pkg"], false),
            importers(&["transpilePackages[]"])
        );
        let both = "export default { transpilePackages: ['pkg'], env: { X: 'pkg' } };";
        assert_eq!(next(both, "pkg"), readers(&["env.X"]));
    }

    #[test]
    fn imports_and_comments() {
        let linked = |name| {
            named(
                Tool::Next,
                "next.config.mjs",
                WRAPPED.as_bytes(),
                &[name],
                true,
            )
        };
        assert_eq!(linked("plugin"), importers(&[]));
        assert_eq!(linked("@acme/other"), importers(&[]));
        assert_eq!(linked("inspector-pkg"), importers(&[]));
        assert!(matches!(next(WRAPPED, "plugin"), Named::Readers(_)));
        let src = "export { helper } from 'pkg/helper';\nexport default {};";
        assert_eq!(
            named(
                Tool::Next,
                "next.config.mjs",
                src.as_bytes(),
                &["pkg"],
                true
            ),
            importers(&[])
        );
        let src = "module.exports = { x: require.resolve('pkg') };";
        assert!(matches!(
            named(Tool::Next, "next.config.js", src.as_bytes(), &["pkg"], true),
            Named::Readers(_)
        ));
        let src = "// pkg used to be transpiled\nexport default { transpilePackages: ['other'] };";
        assert_eq!(next(src, "pkg"), importers(&[]));
        assert_eq!(next(WRAPPED, "tweet"), importers(&[]));
    }

    #[test]
    fn jest_and_vite_fields() {
        let jest = |src: &str, file: &str| named(Tool::Jest, file, src.as_bytes(), &["pkg"], false);
        let src =
            "module.exports = { transformIgnorePatterns: ['/node_modules/(?!(pkg|other)/)'] };";
        assert_eq!(
            jest(src, "jest.config.js"),
            importers(&["transformIgnorePatterns[]"])
        );
        let src = "export default { projects: [{ transformIgnorePatterns: \
                   ['node_modules/(?!pkg/)'] }] };";
        assert_eq!(
            jest(src, "jest.config.ts"),
            importers(&["projects[].transformIgnorePatterns[]"])
        );
        let src = r#"{ "transformIgnorePatterns": ["/node_modules/(?!pkg)"], "testEnvironment": "node" }"#;
        assert_eq!(
            jest(src, "jest.config.json"),
            importers(&["transformIgnorePatterns[]"])
        );
        for src in [
            "const esModules = ['pkg', 'other'].join('|');\nmodule.exports = { \
             transformIgnorePatterns: [`/node_modules/(?!${esModules})`] };",
            "const esModules = ['pkg', 'other'];\nmodule.exports = { transformIgnorePatterns: \
             [`/node_modules/(?!(${esModules.join('|')})/)`, '\\.css$'] };",
            "const esModules = ['pkg'];\nconst config = { transformIgnorePatterns: \
             ['/node_modules/(?!(' + 'x' + ')/)', `node_modules/(?!${esModules.join('|')})`] \
             };\nmodule.exports = config;",
        ] {
            assert_eq!(
                jest(src, "jest.config.js"),
                importers(&["transformIgnorePatterns[] (through the variable esModules)"]),
                "{src}"
            );
        }
        for src in [
            "const esModules = ['pkg'].join('|');\nmodule.exports = { transformIgnorePatterns: \
             [`/node_modules/(?!${esModules})`], testEnvironment: esModules };",
            "const esModules = ['pkg'].join('|');\nmodule.exports = { testPathIgnorePatterns: \
             [`/node_modules/(?!${esModules})`] };",
        ] {
            assert!(
                matches!(jest(src, "jest.config.js"), Named::Readers(_)),
                "{src}"
            );
        }
        for src in [
            "module.exports = { testEnvironment: 'pkg' };",
            "module.exports = { transform: { '\\\\.tsx?$': ['pkg', {}] } };",
            "module.exports = { moduleNameMapper: { '^react$': 'pkg/compat' } };",
            "module.exports = { setupFiles: ['pkg/register'] };",
            "module.exports = { preset: 'pkg' };",
        ] {
            assert!(
                matches!(jest(src, "jest.config.js"), Named::Readers(_)),
                "{src}"
            );
        }
        let vite = |src: &str| {
            named(
                Tool::Vite,
                "vitest.config.ts",
                src.as_bytes(),
                &["pkg"],
                false,
            )
        };
        for (src, field) in [
            (
                "export default defineConfig({ test: { server: { deps: { inline: ['pkg'] } } } });",
                "test.server.deps.inline[]",
            ),
            (
                "export default defineConfig({ test: { deps: { inline: ['pkg', /x/] } } });",
                "test.deps.inline[]",
            ),
            (
                "export default { optimizeDeps: { exclude: ['pkg'] } };",
                "optimizeDeps.exclude[]",
            ),
            (
                "export default mergeConfig(base, { ssr: { noExternal: ['pkg'] } });",
                "ssr.noExternal[]",
            ),
            (
                "export default defineConfig({ test: { projects: [{ test: { deps: { inline: \
                 ['pkg'] } } }] } });",
                "test.projects[].test.deps.inline[]",
            ),
        ] {
            assert_eq!(vite(src), importers(&[field]), "{src}");
        }
        for src in [
            "export default { test: { environment: 'pkg' } };",
            "export default { resolve: { dedupe: ['pkg'] } };",
            "export default { resolve: { alias: { x: 'pkg' } } };",
            "export default { plugins: [react({ jsxImportSource: 'pkg' })] };",
            "export default { test: { include: ['pkg'] } };",
        ] {
            assert!(matches!(vite(src), Named::Readers(_)), "{src}");
        }
    }

    #[test]
    fn tools_by_file_name() {
        assert_eq!(Tool::of("next.config.mjs"), Some(Tool::Next));
        assert_eq!(Tool::of("next.config.ts"), Some(Tool::Next));
        assert_eq!(Tool::of("jest.config.cjs"), Some(Tool::Jest));
        assert_eq!(Tool::of("jest.config.json"), Some(Tool::Jest));
        assert_eq!(Tool::of("vitest.config.mts"), Some(Tool::Vite));
        assert_eq!(Tool::of("vite.config.js"), Some(Tool::Vite));
        assert_eq!(Tool::of("vitest.workspace.ts"), Some(Tool::Vite));
        for f in [
            "babel.config.js",
            ".babelrc",
            ".swcrc",
            "postcss.config.mjs",
            "eslint.config.js",
            "tsconfig.json",
            "next.config.md",
            "jest.config.base.js",
        ] {
            assert_eq!(Tool::of(f), None, "{f}");
        }
    }
}
