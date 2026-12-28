#![allow(clippy::unwrap_used, clippy::expect_used, clippy::print_stdout)]
#![allow(dead_code)]

use std::{fmt::Write as _, path::Path, process::Command};

use crate::support;

fn write(root: &Path, rel: &str, content: &str) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, content).unwrap();
}

fn selects(root: &Path, changed: &str, bind: bool, extra: &[&str]) -> bool {
    let mut c = Command::new(support::harness());
    c.args(["affected", "--tests", "jest", "--changed", changed])
        .args(extra)
        .current_dir(root)
        .env_remove("TURBO_TRACE_DEBUG_ENV")
        .env_remove("TURBO_TRACE_DEBUG_LOADS_PACKAGE")
        .env_remove("TURBO_TRACE_DEBUG_BIND");
    if !bind {
        c.env("TURBO_TRACE_DEBUG_BIND", "0");
    }
    let o = c.output().expect("run the harness");
    assert!(
        o.status.success(),
        "turbotrace failed: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    let out = String::from_utf8(o.stdout).unwrap();
    let v: Vec<&str> = out.lines().collect();
    assert!(v.is_empty() || v == [TEST], "{v:?}");
    !v.is_empty()
}

const TEST: &str = "src/plugins.test.ts";

const NAMED: &str = "fixtures/data.txt";

const CHANGES: [&str; 2] = ["unrelated.txt", NAMED];

const HELPER: &str = "export function getEnv(name: string, fallback: string): string {\n  const \
                      value = process.env[name];\n  if (!value) {\n    return fallback;\n  }\n  \
                      return value;\n}\n";

const UNKNOWN: &str = "(globalThis as any).plugin";

const CONF: &str = "export const other: string = (globalThis as any).plugin;\nexport function \
                    pick(): string {\n  return (globalThis as any).plugin;\n}\n";

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum Kind {
    Require,
    Import,
    Read,
}

impl Kind {
    fn site(self, expr: &str) -> String {
        match self {
            Kind::Require => format!("require({expr})"),
            Kind::Import => format!("import({expr})"),
            Kind::Read => format!("fs.readFileSync({expr}, 'utf8')"),
        }
    }

    fn ext(self) -> &'static str {
        match self {
            Kind::Require | Kind::Import => "js",
            Kind::Read => "txt",
        }
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum Env {
    Helper,
    Nullish,
    Cond,
    Or,
    HelperKept,
    HelperOr,
    OtherFirst,
    Template,
    Concat,
    Twice,
}

impl Env {
    fn expr(self, other: &str) -> String {
        match self {
            Env::Helper | Env::HelperKept => {
                format!("c ? getEnv('WIDGET_PLUGIN', FALLBACK) : {other}")
            }
            Env::HelperOr => format!("getEnv('WIDGET_PLUGIN', '') || {other}"),
            Env::OtherFirst => format!("{other} || getEnv('WIDGET_PLUGIN', FALLBACK)"),
            Env::Template => format!("c ? `${{getEnv('WIDGET_PLUGIN', FALLBACK)}}` : {other}"),
            Env::Concat => format!("c ? getEnv('WIDGET_PLUGIN', FALLBACK) + '' : {other}"),
            Env::Twice => format!(
                "c ? getEnv('WIDGET_PLUGIN', FALLBACK) : (globalThis as any).d ? \
                 getEnv('SECOND_PLUGIN', FALLBACK) : {other}"
            ),
            Env::Nullish => format!("process.env.WIDGET_PLUGIN ?? {other}"),
            Env::Cond => format!("c ? process.env.WIDGET_PLUGIN! : {other}"),
            Env::Or => format!("process.env.WIDGET_PLUGIN || {other}"),
        }
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum Other {
    ParamFromTest,
    ParamArgv,
    ParamFromSource,
    ParamUncalled,
    ParamKnown,
    ParamEscapes,
    Imported,
    CallResult,
    Local,
    LocalArgv,
    Nothing,
}

const ENVS: [Env; 5] = [
    Env::HelperOr,
    Env::OtherFirst,
    Env::Template,
    Env::Concat,
    Env::Twice,
];
const OTHERS: [Other; 10] = [
    Other::ParamFromTest,
    Other::ParamArgv,
    Other::ParamFromSource,
    Other::ParamUncalled,
    Other::ParamKnown,
    Other::ParamEscapes,
    Other::Imported,
    Other::CallResult,
    Other::Local,
    Other::LocalArgv,
];

fn repo(kind: Kind, env: Option<Env>, other: Other) -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    let r = d.path();
    let ext = kind.ext();
    write(r, "package.json", r#"{"name":"r","version":"1.0.0"}"#);
    write(r, "jest.config.js", "module.exports = {};\n");
    write(r, "unrelated.txt", "x\n");
    write(r, NAMED, "x\n");
    write(r, "lib/env.ts", HELPER);
    write(r, "lib/conf.ts", CONF);
    let (imports, expr) = match other {
        Other::ParamFromTest
        | Other::ParamArgv
        | Other::ParamFromSource
        | Other::ParamUncalled
        | Other::ParamKnown
        | Other::ParamEscapes => ("", "other"),
        Other::Imported => (
            "import { other as imported } from '../lib/conf';\n",
            "imported",
        ),
        Other::CallResult => ("import { pick } from '../lib/conf';\n", "pick()"),
        Other::Local => ("", UNKNOWN),
        Other::LocalArgv => ("", "process.argv[2]"),
        Other::Nothing => ("", "''"),
    };
    let expr = match (env, other) {
        (Some(_), Other::Nothing) => "getEnv('WIDGET_PLUGIN', FALLBACK)".to_owned(),
        (Some(e), _) => e.expr(expr),
        (None, _) => expr.to_owned(),
    };
    write(
        r,
        "src/plugins.ts",
        &format!(
            "import fs from 'node:fs';\nimport path from 'node:path';\nimport {{ getEnv }} from \
             '../lib/env';\n{imports}const FALLBACK = path.join(__dirname, \
             'default.{ext}');\nexport const helper = () => getEnv('UNUSED', '');\nexport const \
             NAME = '{NAMED}';\nexport const load = (other: string, c: boolean) => {};\n{}",
            kind.site(&expr),
            if other == Other::ParamEscapes {
                "(globalThis as any).hook = load;\n"
            } else {
                ""
            }
        ),
    );
    let assign = if env == Some(Env::HelperKept) {
        format!("process.env.WIDGET_PLUGIN = {UNKNOWN};\n")
    } else {
        format!("process.env.WIDGET_PLUGIN = path.join(__dirname, '..', 'plugins', 'a.{ext}');\n")
    };
    let test = match other {
        Other::ParamFromTest => format!(
            "import path from 'node:path';\nimport {{ load }} from \
             './plugins';\n{assign}test('p', () => {{ load({UNKNOWN}, true); }});\n"
        ),
        Other::ParamArgv => format!(
            "import path from 'node:path';\nimport {{ load }} from \
             './plugins';\n{assign}test('p', () => {{ load(process.argv[2], true); }});\n"
        ),
        Other::ParamFromSource => {
            write(
                r,
                "src/main.ts",
                &format!(
                    "import {{ load }} from './plugins';\nexport const run = () => \
                     load({UNKNOWN}, true);\n"
                ),
            );
            format!(
                "import path from 'node:path';\nimport {{ run }} from \
                 './main';\n{assign}test('p', () => {{ run(); }});\n"
            )
        }
        Other::ParamUncalled => format!(
            "import path from 'node:path';\nimport {{ helper }} from \
             './plugins';\n{assign}test('p', () => {{ helper(); }});\n"
        ),
        Other::ParamKnown => format!(
            "import path from 'node:path';\nimport {{ load }} from \
             './plugins';\n{assign}test('p', () => {{ load(path.join(__dirname, '..', 'plugins', \
             'b.{ext}'), false); }});\n"
        ),
        Other::ParamEscapes => format!(
            "import path from 'node:path';\nimport './plugins';\n{assign}test('p', () => {{ \
             (globalThis as any).hook({UNKNOWN}, true); }});\n"
        ),
        Other::Imported | Other::CallResult | Other::Local | Other::LocalArgv | Other::Nothing => {
            format!(
                "import path from 'node:path';\nimport {{ load }} from \
                 './plugins';\n{assign}test('p', () => {{ load('', true); }});\n"
            )
        }
    };
    write(r, TEST, &test);
    for f in ["src/default", "plugins/a", "plugins/b"] {
        write(r, &format!("{f}.{ext}"), "module.exports = 0;\n");
    }
    d
}

const COLUMNS: [(bool, &[&str], &str); 4] = [
    (true, &[], "bind"),
    (true, &["--strict"], "bind strict"),
    (false, &[], "no-bind"),
    (false, &["--strict"], "no-bind strict"),
];

type Selected = [[bool; 2]; 4];

fn selected(r: &Path) -> Selected {
    COLUMNS.map(|(bind, extra, _)| CHANGES.map(|c| selects(r, c, bind, extra)))
}

struct Cell {
    selected: Selected,
    resolved: [bool; 2],
}

fn variant(kind: Kind, env: Env, other: Other) -> Cell {
    let d = repo(kind, Some(env), other);
    let r = d.path();
    let named = format!("plugins/a.{}", kind.ext());
    Cell {
        selected: selected(r),
        resolved: [true, false].map(|bind| selects(r, &named, bind, &["--on-uncertain", "ignore"])),
    }
}

type Row = (Other, Selected, Vec<(Env, Cell)>);

fn matrix(kind: Kind) -> (String, Vec<String>) {
    let rows: Vec<Row> = std::thread::scope(|s| {
        let hs: Vec<_> = OTHERS
            .iter()
            .map(|&other| {
                s.spawn(move || {
                    (
                        other,
                        selected(repo(kind, None, other).path()),
                        ENVS.iter()
                            .map(|&e| (e, variant(kind, e, other)))
                            .collect::<Vec<_>>(),
                    )
                })
            })
            .collect();
        hs.into_iter().map(|h| h.join().unwrap()).collect()
    });
    let mark = |b: [bool; 2]| {
        format!(
            "{}{}",
            if b[0] { 'u' } else { '-' },
            if b[1] { 'n' } else { '-' }
        )
    };
    let yes = |b: bool| if b { "yes" } else { "no" };
    let mut table = String::new();
    let mut holes = Vec::new();
    let mut vacuous = Vec::new();
    writeln!(
        table,
        "{kind:?}: which changes select the test (u: unrelated.txt, n: {NAMED}), control → \
         variant, per column [{}]",
        COLUMNS.map(|c| c.2).join(" | ")
    )
    .unwrap();
    for (other, ctl, cells) in &rows {
        for (env, cell) in cells {
            let cols: Vec<String> = (0..4)
                .map(|i| format!("{}→{}", mark(ctl[i]), mark(cell.selected[i])))
                .collect();
            let lost: Vec<&str> = (0..4)
                .filter(|&i| (0..2).any(|c| ctl[i][c] && !cell.selected[i][c]))
                .map(|i| COLUMNS[i].2)
                .collect();
            let what = format!("{kind:?} / {env:?} / {other:?}");
            writeln!(
                table,
                "  {what:<38} {}  resolved {}{}",
                cols.join(" | "),
                cell.resolved.map(yes).join("/"),
                if lost.is_empty() { "" } else { "   <-- LOST" }
            )
            .unwrap();
            if !lost.is_empty() {
                holes.push(format!("{what}: {}", lost.join(", ")));
            }
            if cell.resolved != [*env != Env::HelperKept; 2] {
                vacuous.push(what);
            }
        }
    }
    writeln!(
        table,
        "  (the variable's file is no dependency by an edge in: {vacuous:?})"
    )
    .unwrap();
    (table, holes)
}

fn check(kind: Kind) {
    let (table, holes) = matrix(kind);
    println!("{table}");
    assert!(
        holes.is_empty(),
        "resolving the environment alternative closed the other one in {holes:#?}\n{table}"
    );
}

fn mirror(kind: Kind) {
    let mut table = String::new();
    let mut holes = Vec::new();
    let mark = |b: [bool; 2]| {
        format!(
            "{}{}",
            if b[0] { 'u' } else { '-' },
            if b[1] { 'n' } else { '-' }
        )
    };
    for env in [Env::Helper, Env::HelperKept] {
        let ctl = selected(repo(kind, Some(env), Other::Nothing).path());
        let cells: Vec<(Other, Selected)> = std::thread::scope(|s| {
            let hs: Vec<_> = OTHERS
                .iter()
                .map(|&other| {
                    s.spawn(move || (other, selected(repo(kind, Some(env), other).path())))
                })
                .collect();
            hs.into_iter().map(|h| h.join().unwrap()).collect()
        });
        for (other, sel) in cells {
            let cols: Vec<String> = (0..4)
                .map(|i| format!("{}→{}", mark(ctl[i]), mark(sel[i])))
                .collect();
            let lost: Vec<&str> = (0..4)
                .filter(|&i| (0..2).any(|c| ctl[i][c] && !sel[i][c]))
                .map(|i| COLUMNS[i].2)
                .collect();
            let what = format!("{kind:?} / {env:?} / {other:?}");
            writeln!(
                table,
                "  {what:<38} {}{}",
                cols.join(" | "),
                if lost.is_empty() { "" } else { "   <-- LOST" }
            )
            .unwrap();
            if !lost.is_empty() {
                holes.push(format!("{what}: {}", lost.join(", ")));
            }
        }
    }
    println!(
        "{kind:?} mirror: env alone → both, per column [{}]\n{table}",
        COLUMNS.map(|c| c.2).join(" | ")
    );
    assert!(
        holes.is_empty(),
        "the other alternative closed the environment's in {holes:#?}\n{table}"
    );
}

#[test]
fn mirror_require() {
    mirror(Kind::Require);
}

#[test]
fn mirror_import() {
    mirror(Kind::Import);
}

#[test]
fn mirror_read() {
    mirror(Kind::Read);
}

#[test]
fn more_forms_require() {
    check(Kind::Require);
}

#[test]
fn more_forms_import() {
    check(Kind::Import);
}

#[test]
fn more_forms_read() {
    check(Kind::Read);
}
