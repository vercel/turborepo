//! Tests of the environment facts ([`super::env`]).

use turborepo_trace_core::{
    Origin,
    env::{EnvAlt, EnvBase, EnvFact, EnvName, EnvPart, EnvTerm, EnvValue},
};

use crate::{
    extract::{ScanOptions, scan_named},
    lexer::Dialect,
};

fn facts(name: &str, src: &str) -> Vec<EnvFact> {
    let dialect = Dialect::from_path(std::path::Path::new(name));
    scan_named(
        src.as_bytes(),
        dialect,
        ScanOptions {
            env_facts: true,
            ..ScanOptions::default()
        },
        Some(name),
    )
    .facts
}

fn sets(fs: &[EnvFact]) -> Vec<(String, u32, EnvValue)> {
    fs.iter()
        .filter_map(|f| match f {
            EnvFact::Set {
                name, line, value, ..
            } => Some((name.clone(), *line, value.clone())),
            _ => None,
        })
        .collect()
}

fn uses(fs: &[EnvFact]) -> Vec<(u32, Origin, EnvValue)> {
    fs.iter()
        .filter_map(|f| match f {
            EnvFact::Use {
                line,
                origin,
                value,
                ..
            } => Some((*line, Origin::ALL[*origin as usize], value.clone())),
            _ => None,
        })
        .collect()
}

fn helper<'a>(fs: &'a [EnvFact], name: &str) -> Option<&'a EnvValue> {
    fs.iter().find_map(|f| match f {
        EnvFact::Helper { export, value } if export == name => Some(value),
        _ => None,
    })
}

fn term(base: EnvBase, parts: Vec<EnvPart>) -> EnvAlt {
    EnvAlt::Term(EnvTerm { base, parts })
}

fn lit(s: &str) -> EnvAlt {
    EnvAlt::Term(EnvTerm::str(s))
}

fn var(name: &str) -> EnvPart {
    EnvPart::Var(EnvName::Name(name.to_owned()))
}

/// `readFile(envOr(NAME, DEFAULT))` with a helper imported from a workspace
/// package.
#[test]
fn use_through_an_imported_helper() {
    let fs = facts(
        "client.ts",
        "import { envOr } from '@acme/settings';\nimport { readFile } from \
         'node:fs/promises';\nconst CERT = '/etc/ssl/acme/client.pem';\nexport async function \
         clientCert() {\n  return readFile(envOr('ACME_CLIENT_CERT', CERT), 'utf8');\n}\n",
    );
    let us = uses(&fs);
    assert_eq!(us.len(), 1, "{fs:?}");
    let (line, origin, value) = &us[0];
    assert_eq!((*line, *origin), (5, Origin::Call));
    assert_eq!(value.alts, [term(EnvBase::Str, vec![EnvPart::Call(0)])]);
    let c = &value.calls[0];
    assert_eq!(
        (c.module.as_str(), c.export.as_str()),
        ("@acme/settings", "envOr")
    );
    assert_eq!(c.args[0].value, [lit("ACME_CLIENT_CERT")]);
    assert_eq!(c.args[1].value, [lit("/etc/ssl/acme/client.pem")]);
}

/// The helper call bound to a constant first, and a helper with a callback
/// fallback.
#[test]
fn use_through_a_const_and_a_callback() {
    let fs = facts(
        "client.ts",
        "import fs from 'node:fs';\nimport { required, envOrElse } from '@acme/settings';\nconst \
         keyFile = required('SIGNING_KEY_FILE');\nexport const a = () => fs.readFileSync(keyFile, \
         'utf8');\nexport const b = () => fs.readFileSync(envOrElse('B_FILE', () => '/etc/b'), \
         'utf8');\n",
    );
    let us = uses(&fs);
    assert_eq!(us.len(), 2, "{fs:?}");
    assert_eq!(us[0].2.calls[0].export, "required");
    assert_eq!(us[0].2.calls[0].args[0].value, [lit("SIGNING_KEY_FILE")]);
    let cb = &us[1].2.calls[0];
    assert_eq!(cb.export, "envOrElse");
    assert_eq!(cb.args[1].value, []);
    assert_eq!(cb.args[1].returns, Some(vec![lit("/etc/b")]));
}

/// `process.env.X` through a const and a guard.
#[test]
fn use_of_a_variable_through_a_const_and_a_guard() {
    let fs = facts(
        "client.ts",
        "import { readFileSync } from 'node:fs';\nconst pricesPath = \
         process.env.PRICES_FIXTURE;\nexport const prices = pricesPath\n  ? \
         JSON.parse(readFileSync(pricesPath, 'utf8'))\n  : [];\n",
    );
    let us = uses(&fs);
    assert_eq!(us.len(), 1, "{fs:?}");
    assert_eq!(us[0].1, Origin::Env);
    assert_eq!(
        us[0].2.alts,
        [term(EnvBase::Str, vec![var("PRICES_FIXTURE")])]
    );
}

/// A variable as the head of a path, a fallback, and a derived value.
#[test]
fn use_templates() {
    let fs = facts(
        "tool.mjs",
        "import fs from 'node:fs';\nimport path from \
         'node:path';\nfs.readFileSync(path.join(process.env.DATA_DIR, 'seed', \
         'a.json'));\nfs.readFileSync(process.env.CONFIG_FILE ?? path.join(import.meta.dirname, \
         'default.json'));\nfs.readFileSync(process.env.LIST.split(',')[0]);\nrequire(process.env.\
         PLUGIN_MODULE);\n",
    );
    let us = uses(&fs);
    assert_eq!(us.len(), 4, "{fs:?}");
    assert_eq!(
        us[0].2.alts,
        [term(
            EnvBase::Str,
            vec![var("DATA_DIR"), EnvPart::Lit("/seed/a.json".into())]
        )]
    );
    // The fallback is an ordinary reference of the site; the fact has the variable.
    assert_eq!(us[1].2.alts, [term(EnvBase::Str, vec![var("CONFIG_FILE")])]);
    // A value derived from a variable is not the variable.
    assert!(matches!(us[2].2.alts.as_slice(), [EnvAlt::Unknown(_)]));
    assert_eq!(
        us[3].2.alts,
        [term(EnvBase::Str, vec![var("PLUGIN_MODULE")])]
    );
}

/// Assignments: `process.env.X = v`, restore from a saved value, a test
/// server's environment object, `stubEnv`, a spawn `env`, a shell command line.
#[test]
fn assignments() {
    let fs = facts(
        "setup.test.ts",
        "import path from 'node:path';\nimport { vi } from 'vitest';\nimport { spawn } from \
         'node:child_process';\nconst original = process.env.PRICES_FIXTURE;\nbeforeEach(() => \
         {\n  process.env.PRICES_FIXTURE = '/tmp/prices-fixture.json';\n  \
         process.env['FIXTURE_FILE'] = path.join(__dirname, 'fixtures', 'a.json');\n  \
         vi.stubEnv('STUBBED_FILE', path.resolve(__dirname, \
         '../data/b.json'));\n});\nafterEach(() => { process.env.PRICES_FIXTURE = original; \
         });\nclass Harness {\n  private readonly catalog = path.join(__dirname, \
         'catalog.json');\n  async childEnv() {\n    return { HARNESS_CATALOG: this.catalog, \
         HARNESS_TOKEN: 'fake' };\n  }\n}\nspawn('node', ['x.js'], { env: { ...process.env, \
         CHILD_CONFIG: computeIt() } });\nexecSync('SHELL_FILE=./conf/c.json node \
         run.js');\nprocess.env.NOT_A_PATH = undefined;\n",
    );
    let got: Vec<(String, u32, Vec<EnvAlt>)> = sets(&fs)
        .into_iter()
        .map(|(n, l, v)| (n, l, v.alts))
        .collect();
    let find = |name: &str| -> Vec<&Vec<EnvAlt>> {
        got.iter().filter(|g| g.0 == name).map(|g| &g.2).collect()
    };
    assert_eq!(
        find("PRICES_FIXTURE"),
        [
            &vec![lit("/tmp/prices-fixture.json")],
            // Restoring the saved value: the variable itself.
            &vec![term(EnvBase::Str, vec![var("PRICES_FIXTURE")])],
        ],
        "{got:?}"
    );
    assert_eq!(
        find("FIXTURE_FILE"),
        [&vec![term(
            EnvBase::FileDir,
            vec![EnvPart::Lit("fixtures/a.json".into())]
        )]]
    );
    assert_eq!(
        find("STUBBED_FILE"),
        [&vec![term(
            EnvBase::FileDir,
            vec![EnvPart::Lit("../data/b.json".into())]
        )]]
    );
    assert_eq!(
        find("HARNESS_CATALOG"),
        [&vec![term(
            EnvBase::FileDir,
            vec![EnvPart::Lit("catalog.json".into())]
        )]]
    );
    assert_eq!(find("HARNESS_TOKEN"), [&vec![lit("fake")]]);
    assert!(matches!(
        find("CHILD_CONFIG").as_slice(),
        [alts] if matches!(alts.as_slice(), [EnvAlt::Unknown(_)])
    ));
    assert_eq!(find("SHELL_FILE"), [&vec![lit("./conf/c.json")]]);
    // Never a path: not recorded.
    assert!(find("NOT_A_PATH").is_empty());
    // The line of the first assignment.
    assert_eq!(got.iter().find(|g| g.0 == "PRICES_FIXTURE").unwrap().1, 6);
}

/// Assertions and test names are not assignments; a temporary path is outside
/// the repository.
#[test]
fn not_assignments() {
    let fs = facts(
        "a.test.ts",
        "import os from 'node:os';\nimport path from \
         'node:path';\nexpect(spy).toHaveBeenCalledWith('TOKEN_FILE', \
         expect.anything());\nit('TOKEN_FILE', () => {});\nconsole.log('TOKEN_FILE', \
         value);\nprocess.env.TOKEN_FILE = path.join(os.tmpdir(), 'token');\ndelete \
         process.env.TOKEN_FILE;\nconst x = process.env.TOKEN_FILE === 'TOKEN_FILE';\n",
    );
    assert_eq!(sets(&fs), [], "{fs:?}");
}

/// The helper family: a variable named by a parameter, with a fallback
/// parameter, a fallback callback, a rest parameter, and a function that
/// delegates.
#[test]
fn helpers() {
    let fs = facts(
        "index.ts",
        "export function firstSet(...keys: string[]): string {\n  for (const key of keys) {\n    \
         const found = process.env[key];\n    if (found) {\n      return found;\n    }\n  }\n  \
         if (process.env.ENV_PLACEHOLDERS === '1') {\n    return keys[0] ?? 'PLACEHOLDER';\n  \
         }\n  throw new Error('none of ' + keys.join(' / ') + ' is set');\n}\nexport function \
         required(key: string): string {\n  return firstSet(key);\n}\nexport function envOr(key: \
         string, otherwise: string): string {\n  const found = process.env[key];\n  if (!found) \
         {\n    note(key);\n    return otherwise;\n  }\n  return found;\n}\nexport function \
         envOrElse(key: string, otherwise: () => string): string {\n  const found = \
         process.env[key];\n  if (!found) {\n    const computed = otherwise();\n    note(key);\n    \
         return computed;\n  }\n  return found;\n}\nexport function inTests(): boolean {\n  \
         return process.env.CI_STAGE === 'unit';\n}\nexport function upper(key: string): string \
         {\n  return (process.env[key] ?? '').toUpperCase();\n}\nfunction note(key: string) {}\n",
    );
    let arg_var = |i: u32| term(EnvBase::Str, vec![EnvPart::Var(EnvName::Arg(i))]);
    let arg = |i: u32| term(EnvBase::Str, vec![EnvPart::Arg(i)]);
    assert_eq!(
        helper(&fs, "envOr").map(|v| v.alts.clone()),
        Some(vec![arg(1), arg_var(0)]),
        "{fs:?}"
    );
    assert_eq!(
        helper(&fs, "envOrElse").map(|v| v.alts.clone()),
        Some(vec![
            term(EnvBase::Str, vec![EnvPart::ArgCall(1)]),
            arg_var(0)
        ])
    );
    let any = helper(&fs, "required").expect("required").alts.clone();
    assert!(any.contains(&arg_var(0)), "{any:?}");
    assert!(any.contains(&arg(0)), "{any:?}");
    assert!(any.contains(&lit("PLACEHOLDER")), "{any:?}");
    let or = helper(&fs, "firstSet").expect("firstSet").alts.clone();
    for i in 0..4 {
        assert!(or.contains(&arg_var(i)), "{or:?}");
    }
    // Not a string, and a derived value: no helper.
    assert_eq!(helper(&fs, "inTests"), None);
    assert_eq!(helper(&fs, "upper"), None);
}

/// Files without references still give their assignments; files without
/// candidates are not parsed.
#[test]
fn files_without_references() {
    let fs = facts(
        "env.js",
        "export const testEnv = { DATA_FILE: '/srv/data.json' };\n",
    );
    assert_eq!(
        sets(&fs)
            .into_iter()
            .map(|(n, _, v)| (n, v.alts))
            .collect::<Vec<_>>(),
        [("DATA_FILE".to_owned(), vec![lit("/srv/data.json")])]
    );
    // Constants, typed declarations, case labels, import lists, string values and
    // comments are not assignments of a variable.
    assert!(!super::env::may_have_facts(
        b"import { AAA, BBB } from './c';\nconst MAX_SIZE = 3;\nconst X_Y: number = 1;\n\
          export const a = MAX_SIZE + 1;\nfoo(a == B_C, MAX_SIZE);\n\
          switch (a) { case FOO_BAR: break; }\nconst m = { method: 'POST', other: [AAA] };\n\
          // NOTE: see DATA_FILE: docs\nconst t = a ? AAA : BBB;\n\
          const s = 'AAA: BBB // CCC';\n",
        Dialect::JS,
    ));
    for src in [
        "x = { DATA_FILE: 1 }",
        "process.env.DATA_FILE = 'a'",
        "stub('DATA_FILE', v)",
        "env['DATA_FILE'] = v",
        "run(`DATA_FILE=${f} cmd`)",
        "process.env[name]",
        "process.env.lower ??= v",
        "x = {\n  // why\n  DATA_FILE: v,\n}",
        "x = { a: 1, /* c */ 'DATA_FILE': v }",
        "spawn(c, { env: { ...process.env, DATA_FILE } })",
        "set(v,\n  'DATA_FILE',\n)",
        "cfg.DATA_FILE ||= v",
        "x = {\n  // why\n  'DATA_FILE': v,\n}",
        "const o = { /* c */ DATA_FILE: `v // w` }",
        "const u = 'http://x'; set('DATA_FILE', v)",
        "const s = `${ { DATA_FILE: 1 } }`",
        "const re = a / b; set('DATA_FILE', v)",
        "const re = /'/; const cfg = { DATA_FILE: '/srv/data.json' };",
    ] {
        assert!(
            super::env::may_have_facts(src.as_bytes(), Dialect::JS),
            "{src}"
        );
    }
}

/// A quote inside a regex literal is not a string delimiter: the prefilter has
/// to find an object key, or a string argument, later on the same line.
#[test]
fn regex_literal_quotes_do_not_hide_environment_facts() {
    let src = "const re = /'/; const cfg = { DATA_FILE: '/srv/data.json' };\n";
    assert!(super::env::may_have_facts(src.as_bytes(), Dialect::JS));
    let fs = facts("regex.js", src);
    assert_eq!(
        sets(&fs)
            .into_iter()
            .map(|(n, _, v)| (n, v.alts))
            .collect::<Vec<_>>(),
        [("DATA_FILE".to_owned(), vec![lit("/srv/data.json")])]
    );

    let src = "const re = /\"/; vi.stubEnv('DATA_FILE', '/srv/data.json');\n";
    assert!(super::env::may_have_facts(src.as_bytes(), Dialect::JS));
    let fs = facts("regex.js", src);
    assert_eq!(
        sets(&fs)
            .into_iter()
            .map(|(n, _, v)| (n, v.alts))
            .collect::<Vec<_>>(),
        [("DATA_FILE".to_owned(), vec![lit("/srv/data.json")])]
    );
}

/// A contextual keyword (`of`) followed by division can be lexed as a regex
/// through the next `/`; the prefilter must not hide an object key between.
#[test]
fn division_after_contextual_keyword_does_not_hide_environment_facts() {
    let src = "const of = 8, cfg = { half: of / 2, DATA_FILE: 'data.json', quarter: of / 4 };\n";
    assert!(super::env::may_have_facts(src.as_bytes(), Dialect::JS));
    let fs = facts("division.js", src);
    assert_eq!(
        sets(&fs)
            .into_iter()
            .map(|(n, _, v)| (n, v.alts))
            .collect::<Vec<_>>(),
        [("DATA_FILE".to_owned(), vec![lit("data.json")])]
    );

    // The apparent regex can end at a slash inside a string, leaving the key
    // inside a mis-lexed string token after the regex.
    let src = "const of = 8, cfg = { half: of / 2, y: 'a/b', DATA_FILE: 'data.json', quarter: of \
               / 4 };\n";
    assert!(super::env::may_have_facts(src.as_bytes(), Dialect::JS));
    let fs = facts("division.js", src);
    assert_eq!(
        sets(&fs)
            .into_iter()
            .map(|(n, _, v)| (n, v.alts))
            .collect::<Vec<_>>(),
        [("DATA_FILE".to_owned(), vec![lit("data.json")])]
    );

    // Division after a function-expression body can also be mis-lexed as a
    // regex, with the closing quote of `a/b` starting a string that swallows
    // the key.
    let src = "const n = function() {} / 2, y = 'a/b', cfg = { DATA_FILE: 'data.json' };\n";
    assert!(super::env::may_have_facts(src.as_bytes(), Dialect::JS));
    let fs = facts("function-division.js", src);
    assert_eq!(
        sets(&fs)
            .into_iter()
            .map(|(n, _, v)| (n, v.alts))
            .collect::<Vec<_>>(),
        [("DATA_FILE".to_owned(), vec![lit("data.json")])]
    );

    // TypeScript generic type arguments end in `>`, which the lexer also
    // treats as a regex-allowing predecessor.
    let src = "type box<T> = number; const n = 8 as box<number> / 2, y = \"a/b\", cfg = { \
               DATA_FILE: \"data.json\" };\n";
    assert!(super::env::may_have_facts(src.as_bytes(), Dialect::TS));
    let fs = facts("generic-division.ts", src);
    assert_eq!(
        sets(&fs)
            .into_iter()
            .map(|(n, _, v)| (n, v.alts))
            .collect::<Vec<_>>(),
        [("DATA_FILE".to_owned(), vec![lit("data.json")])]
    );
}

/// Facts are off without the scan option, and for declaration files.
#[test]
fn facts_are_opt_in() {
    let ex = scan_named(
        b"process.env.DATA_FILE = '/srv/x';\n",
        Dialect::JS,
        ScanOptions::default(),
        Some("a.js"),
    );
    assert!(ex.facts.is_empty());
}

/// A chain of top-level functions that ends in a computed environment read.
/// Discovery follows the calls up the chain; following one link per round over
/// every body is cubic in the number of functions.
#[test]
fn a_delegation_chain_is_not_rescanned() {
    let n = 1500;
    let mut src = String::new();
    for i in 0..n {
        src.push_str(&format!(
            "function f{i}(k: string): string {{ return f{}(k); }}\n",
            i + 1
        ));
    }
    src.push_str(&format!(
        "function f{n}(k: string): string {{ return process.env[k] ?? 'none'; }}\nexport function \
         read(k: string): string {{ return f0(k); }}\n"
    ));
    let start = std::time::Instant::now();
    let _ = facts("chain.ts", &src);
    let elapsed = start.elapsed();
    assert!(elapsed.as_secs() < 20, "{elapsed:?}");
}

/// The call chain is followed across more than one function, and a function
/// past the file's discovery budget is still a candidate, so the helper at the
/// head of the chain is found.
#[test]
fn helper_discovery_follows_calls_through_the_budget() {
    let short = "function inner(k: string): string { return process.env[k]; }\nfunction mid(k: \
                 string): string { return inner(k); }\nexport function read(k: string): string { \
                 return mid(k); }\n";
    assert_eq!(
        helper(&facts("chain.ts", short), "read").map(|v| v.alts.clone()),
        Some(vec![term(
            EnvBase::Str,
            vec![EnvPart::Var(EnvName::Arg(0))]
        )])
    );
    let mut deep = String::from("export function read(k: string): string { return f4200(k); }\n");
    for i in 0..4200 {
        deep.push_str(&format!(
            "function f{i}(k: string): string {{ return f{}(k); }}\n",
            i + 1
        ));
    }
    deep.push_str("function f4200(k: string): string { return process.env[k]; }\n");
    let start = std::time::Instant::now();
    let fs = facts("deep.ts", &deep);
    let elapsed = start.elapsed();
    assert!(elapsed.as_secs() < 20, "{elapsed:?}");
    assert_eq!(
        helper(&fs, "read").map(|v| v.alts.clone()),
        Some(vec![term(
            EnvBase::Str,
            vec![EnvPart::Var(EnvName::Arg(0))]
        )])
    );
}

/// Thousands of declarations of one name cost discovery no more than the same
/// file with every declaration named apart: each is one caller of the name,
/// not an edge to every declaration that has it.
#[test]
fn same_named_functions_do_not_multiply_edges() {
    let file = |same: bool| {
        let mut src = String::new();
        for i in 0..20_000 {
            let name = if same {
                String::from("samefn")
            } else {
                format!("f{i:05}")
            };
            src.push_str(&format!("function {name}(): string;\n"));
        }
        src.push_str(if same {
            "function samefn(): string { return process.env[x] ?? 'none'; }\nexport function \
             read(x: string): string { return samefn(x); }\n"
        } else {
            "function impl(): string { return process.env[x] ?? 'none'; }\nexport function read(x: \
             string): string { return impl(x); }\n"
        });
        src
    };
    let timed = |src: &str| {
        let start = std::time::Instant::now();
        let _ = facts("overloads.ts", src);
        start.elapsed()
    };
    let same = timed(&file(true));
    let apart = timed(&file(false));
    assert!(
        same < apart * 3 + std::time::Duration::from_secs(1),
        "same-named {same:?}, named apart {apart:?}"
    );
}

/// A delegating function with a non-ASCII name is followed like any other.
#[test]
fn helper_discovery_follows_a_unicode_name() {
    let fs = facts(
        "uni.ts",
        "function 読む(k: string): string { return process.env[k] ?? 'none'; }\nexport function \
         read(k: string): string { return 読む(k); }\n",
    );
    assert_eq!(
        helper(&fs, "read").map(|v| v.alts.clone()),
        Some(vec![
            term(EnvBase::Str, vec![EnvPart::Var(EnvName::Arg(0))]),
            lit("none"),
        ])
    );
}

/// JavaScript identifiers may continue with combining marks and joiners; the
/// backward callee scan has to keep all of them.
#[test]
fn helper_discovery_follows_unicode_marks_and_joiners() {
    for callee in ["read\u{0301}", "read\u{200c}", "read\u{200d}"] {
        let src = format!(
            "function {callee}(k: string): string {{ return process.env[k] ?? 'none'; }}\nexport \
             function read(k: string): string {{ return {callee}(k); }}\n"
        );
        let fs = facts("uni.ts", &src);
        assert_eq!(
            helper(&fs, "read").map(|v| v.alts.clone()),
            Some(vec![
                term(EnvBase::Str, vec![EnvPart::Var(EnvName::Arg(0))]),
                lit("none"),
            ]),
            "callee {callee:?}"
        );
    }
}

/// Repeated candidate variable names in one call are evaluated once rather than
/// per argument pair.
#[test]
fn call_with_many_repeated_names_stays_linear() {
    let mut src = String::from("set(");
    for i in 0..20_000 {
        if i > 0 {
            src.push(',');
        }
        src.push_str("'FOO_BAR'");
    }
    src.push_str(");\n");
    let start = std::time::Instant::now();
    let fs = facts("many.js", &src);
    assert!(start.elapsed().as_secs() < 5, "{:?}", start.elapsed());
    assert_eq!(
        sets(&fs)
            .into_iter()
            .map(|(n, _, v)| (n, v.alts))
            .collect::<Vec<_>>(),
        [("FOO_BAR".to_owned(), vec![lit("FOO_BAR")])]
    );
}

/// Distinct candidate variable names past `MAX_ALTS` stop evaluating once every
/// name must overflow, instead of building quadratic argument combinations.
#[test]
fn call_with_many_distinct_names_stays_linear() {
    let mut src = String::from("set(");
    for i in 0..5_000 {
        if i > 0 {
            src.push(',');
        }
        src.push_str(&format!("'VAR_{i}'"));
    }
    src.push_str(");\n");
    let start = std::time::Instant::now();
    let fs = facts("distinct.js", &src);
    assert!(start.elapsed().as_secs() < 5, "{:?}", start.elapsed());
    let got = sets(&fs);
    assert_eq!(got.len(), 5_000);
    assert!(
        got.iter()
            .all(|(_, _, v)| matches!(v.alts.as_slice(), [EnvAlt::Unknown(_)])),
        "{:?}",
        &got[..got.len().min(5)]
    );
}

/// Call-argument collection preserves exact alternatives for single, repeated,
/// and multiple candidate names, including the `MAX_ALTS` boundary.
#[test]
fn call_argument_semantics() {
    let fs = facts(
        "calls.js",
        "const same = 'SAME_VAR';\nset('ONE_VAR', '/srv/a.json');\nset('EMPTY_VAR', \
         undefined);\nset('DUP_VAR', 'DUP_VAR', '/srv/b.json');\nset('LEFT_VAR', '/srv/c.json', \
         'RIGHT_VAR');\nset('SAME_VAR', same);\n",
    );
    let got: Vec<(String, Vec<EnvAlt>)> =
        sets(&fs).into_iter().map(|(n, _, v)| (n, v.alts)).collect();
    let find = |name: &str| -> Vec<&Vec<EnvAlt>> {
        got.iter().filter(|g| g.0 == name).map(|g| &g.1).collect()
    };
    assert_eq!(find("ONE_VAR"), [&vec![lit("/srv/a.json")]]);
    assert!(find("EMPTY_VAR").is_empty());
    assert_eq!(find("DUP_VAR"), [&vec![lit("DUP_VAR"), lit("/srv/b.json")]]);
    assert_eq!(
        find("LEFT_VAR"),
        [&vec![lit("/srv/c.json"), lit("RIGHT_VAR")]]
    );
    assert_eq!(
        find("RIGHT_VAR"),
        [&vec![lit("LEFT_VAR"), lit("/srv/c.json")]]
    );
    assert_eq!(find("SAME_VAR"), [&vec![lit("SAME_VAR")]]);

    let mut exact = String::from("set('AT_CAP'");
    for i in 0..64 {
        exact.push_str(&format!(",'/p/{i}'"));
    }
    exact.push_str(");\n");
    let exact_sets = sets(&facts("exact.js", &exact));
    assert_eq!(exact_sets.len(), 1);
    assert_eq!(exact_sets[0].2.alts.len(), 64);

    let mut over = String::from("set('OVER_CAP'");
    for i in 0..65 {
        over.push_str(&format!(",'/p/{i}'"));
    }
    over.push_str(");\n");
    let over_sets = sets(&facts("over.js", &over));
    assert_eq!(over_sets.len(), 1);
    assert!(matches!(
        over_sets[0].2.alts.as_slice(),
        [EnvAlt::Unknown(_)]
    ));
}

/// Exhausting the collector's per-file evaluation budget emits a conservative
/// unknown rather than evaluating tens of thousands of arguments or dropping
/// the variable.
#[test]
fn collector_budget_emits_conservative_unknown() {
    let mut src = String::from("set('BUDGET_VAR'");
    for _ in 0..15_000 {
        src.push_str(",'same'");
    }
    src.push_str(");\nprocess.env.AFTER_BUDGET = '/srv/later.json';\n");
    let start = std::time::Instant::now();
    let fs = facts("budget.js", &src);
    assert!(start.elapsed().as_secs() < 5, "{:?}", start.elapsed());
    let got = sets(&fs);
    assert_eq!(got.len(), 2, "{got:?}");
    assert_eq!(got[0].0, "BUDGET_VAR");
    assert!(
        matches!(got[0].2.alts.as_slice(), [EnvAlt::Unknown(_)]),
        "{got:?}"
    );
    assert_eq!(got[1].0, "AFTER_BUDGET");
    assert!(
        matches!(got[1].2.alts.as_slice(), [EnvAlt::Unknown(_)]),
        "{got:?}"
    );
}

/// Upper-case expression statements on one line: every candidate asks which
/// byte precedes it, and the prefilter answers every query in one forward pass
/// instead of rescanning the text before each one.
#[test]
fn single_line_of_candidates_is_prefiltered_once() {
    let mut src = String::new();
    for _ in 0..40_000 {
        src.push_str("AAAA;");
    }
    let start = std::time::Instant::now();
    assert!(!super::env::may_have_facts(src.as_bytes(), Dialect::JS));
    assert!(start.elapsed().as_secs() < 5, "{:?}", start.elapsed());
    src.push_str("x = { DATA_FILE: v };");
    assert!(super::env::may_have_facts(src.as_bytes(), Dialect::JS));
}

/// A file past the flow pass's size bound is not scanned: the prefilter reports
/// a possible fact and the bounded pass decides.
#[test]
fn file_past_the_flow_size_bound_is_not_scanned() {
    let src = vec![b' '; super::MAX_BYTES + 1];
    assert!(super::env::may_have_facts(&src, Dialect::JS));
}

/// A file of candidates on one line still gives the assignment at its end.
#[test]
fn assignment_after_a_line_of_candidates() {
    let mut src = String::new();
    for _ in 0..2_000 {
        src.push_str("AAAA;");
    }
    src.push_str("process.env.DATA_FILE = '/srv/data.json';\n");
    let fs = facts("line.js", &src);
    assert_eq!(
        sets(&fs)
            .into_iter()
            .map(|(n, _, v)| (n, v.alts))
            .collect::<Vec<_>>(),
        [("DATA_FILE".to_owned(), vec![lit("/srv/data.json")])]
    );
}
