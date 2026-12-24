#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};

use turborepo_trace_core::eval::{Value, path};

use super::module::{ModuleHost, module_exports};
use crate::{
    extract::config::{ConfigHost, ConfigModule, ConfigVal, eval_config},
    lexer::Dialect,
};

const CONFIG_FILE_PREFIXES: &[&str] = &[
    "jest.config.",
    "vitest.config.",
    "playwright.config.",
    "vitest.workspace.",
    "vite.config.",
    "next.config.",
];

fn fixture_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../turborepo-trace-testkit/fixtures")
        .canonicalize()
        .unwrap()
}

fn collect_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if path.file_name().and_then(|s| s.to_str()) == Some("node_modules") {
                continue;
            }
            collect_files(&path, out);
        } else if let Some(name) = path.file_name().and_then(|s| s.to_str())
            && CONFIG_FILE_PREFIXES.iter().any(|p| name.starts_with(p))
        {
            out.push(path);
        }
    }
}

const EXTENSIONS: &[&str] = &["js", "cjs", "mjs", "ts", "cts", "mts", "json"];
const MAX_DEPTH: u32 = 8;

fn resolve_local(dir: &Path, spec: &str) -> Option<PathBuf> {
    let base = if spec.starts_with('/') {
        PathBuf::from(spec)
    } else {
        dir.join(spec)
    };
    if base.is_file() {
        return Some(base);
    }
    let s = base.to_string_lossy().to_string();
    for ext in EXTENSIONS {
        let p = PathBuf::from(format!("{s}.{ext}"));
        if p.is_file() {
            return Some(p);
        }
    }
    for ext in EXTENSIONS {
        let p = base.join(format!("index.{ext}"));
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

struct ConfigFs {
    dir: PathBuf,
    depth: u32,
}

impl ConfigHost for ConfigFs {
    fn load(&mut self, spec: &str) -> Result<ConfigModule, String> {
        if self.depth == 0 {
            return Err("helper depth".into());
        }
        let file = resolve_local(&self.dir, spec).ok_or_else(|| "not found".to_string())?;
        let src = std::fs::read(&file).map_err(|e| e.to_string())?;
        let mut host = ConfigFs {
            dir: file.parent().unwrap_or(Path::new("/")).to_path_buf(),
            depth: self.depth - 1,
        };
        let file_str = file.to_string_lossy().to_string();
        if file.extension().is_some_and(|e| e == "json") {
            let mut wrapped = b"module.exports = ".to_vec();
            wrapped.extend_from_slice(&src);
            Ok(eval_config(&wrapped, Dialect::JS, &file_str, &mut host))
        } else {
            Ok(eval_config(
                &src,
                Dialect::from_path(&file),
                &file_str,
                &mut host,
            ))
        }
    }
}

struct FlowFs {
    dir: PathBuf,
    depth: u32,
}

impl ModuleHost for FlowFs {
    fn load(&mut self, spec: &str) -> Result<ConfigModule, String> {
        if self.depth == 0 {
            return Err("helper depth".into());
        }
        let file = resolve_local(&self.dir, spec).ok_or_else(|| "not found".to_string())?;
        let src = std::fs::read(&file).map_err(|e| e.to_string())?;
        let mut host = FlowFs {
            dir: file.parent().unwrap_or(Path::new("/")).to_path_buf(),
            depth: self.depth - 1,
        };
        let file_str = file.to_string_lossy().to_string();
        if file.extension().is_some_and(|e| e == "json") {
            let mut wrapped = b"module.exports = ".to_vec();
            wrapped.extend_from_slice(&src);
            module_exports(&wrapped, Dialect::JS, &file_str, &mut host)
                .ok_or_else(|| "not analyzable".to_string())
        } else {
            module_exports(&src, Dialect::from_path(&file), &file_str, &mut host)
                .ok_or_else(|| "not analyzable".to_string())
        }
    }
}

fn norm_path(s: &str) -> String {
    match path::normalize(Value::str(s), false) {
        Value::Str(v) => v,
        _ => s.to_string(),
    }
}

/// A canonical rendering that ignores implementation-specific reasons and
/// function identities while keeping keys, values and alternatives.
fn canon(v: &ConfigVal) -> String {
    match v {
        ConfigVal::Null => "null".into(),
        ConfigVal::Bool(b) => b.to_string(),
        ConfigVal::Num(n) => format!("num({n})"),
        ConfigVal::Str(Value::Str(s)) => format!("str({s:?})"),
        ConfigVal::Str(v) | ConfigVal::CwdPath(v) if !v.is_known() => "unknown".into(),
        ConfigVal::Str(v) => format!("pat({})", v.to_specifier()),
        ConfigVal::CwdPath(v) => format!("cwd({})", v.to_specifier()),
        ConfigVal::Regex { source, flags } => format!("regex(/{source}/{flags})"),
        ConfigVal::Resolve { spec, from_dir } => {
            if spec.starts_with("./") || spec.starts_with("../") {
                let joined = path::join([Value::str(from_dir.clone()), Value::str(spec.clone())]);
                match path::normalize(joined, false) {
                    Value::Str(s) => format!("str({s:?})"),
                    other => format!("resolve({spec} @ {from_dir}) [{other:?}]"),
                }
            } else {
                format!("resolve({spec} @ {})", norm_path(from_dir))
            }
        }
        ConfigVal::Arr(xs) => {
            let parts: Vec<String> = xs.iter().map(canon).collect();
            format!("[{}]", parts.join(", "))
        }
        ConfigVal::Obj(o) => {
            let mut s: Vec<String> = o
                .entries
                .iter()
                .map(|(k, v)| format!("{k}: {}", canon(v)))
                .collect();
            if o.open.is_some() {
                s.push("...open".into());
            }
            format!("{{{}}}", s.join(", "))
        }
        ConfigVal::Alts(xs) => {
            let mut parts: Vec<String> = xs.iter().map(canon).collect();
            parts.sort();
            parts.dedup();
            format!("alts({})", parts.join(" | "))
        }
        ConfigVal::Function(_) => "fn".into(),
        ConfigVal::External { module, path } => format!("ext({module}:{})", path.join(".")),
        ConfigVal::Unknown(_) => "unknown".into(),
    }
}

#[derive(Default, Debug)]
struct Outcome {
    same: usize,
    different: Vec<(String, String, String)>,
    declined: Vec<String>,
}

/// The shared fixture trees hold 70 test-runner config files (51
/// `jest.config`, 10 `vitest.config`, 8 `playwright.config`, 1
/// `vitest.workspace`) and 8 more config files the config evaluator reads (4
/// `vite.config`, 4 `next.config`), 78 in all. Both evaluators agree on all 78
/// (`same: 78, different: 0, declined: 0`), including the files with local
/// helper imports (`jest-basic`, `jest-realpath-mapper`, `vitest-alias`,
/// `tsconfig-paths`) and shadowed bindings (`vitest-config-values` binds its
/// own `require`).
#[test]
fn compare_config_and_value_flow() {
    let root = fixture_root();
    let mut files = Vec::new();
    collect_files(&root, &mut files);
    files.sort();
    assert_eq!(files.len(), 78, "measured shared config fixtures");

    let mut counts = [0usize; 6];
    for file in &files {
        let name = file.file_name().unwrap().to_string_lossy();
        let kind = CONFIG_FILE_PREFIXES
            .iter()
            .position(|p| name.starts_with(p))
            .unwrap();
        counts[kind] += 1;
    }
    assert_eq!(
        counts,
        [51, 10, 8, 1, 4, 4],
        "measured breakdown: jest, vitest, playwright, workspace, vite, next"
    );

    let mut out = Outcome::default();
    for file in &files {
        let rel = file.strip_prefix(&root).unwrap().display().to_string();
        let src = std::fs::read(file).unwrap();
        let file_str = file.to_string_lossy().to_string();
        let dir = file.parent().unwrap_or(Path::new("/")).to_path_buf();
        let mut host = ConfigFs {
            dir,
            depth: MAX_DEPTH,
        };
        let expected = eval_config(&src, Dialect::from_path(file), &file_str, &mut host)
            .config()
            .unwrap_or(ConfigVal::Null);
        let mut host = FlowFs {
            dir: file.parent().unwrap_or(Path::new("/")).to_path_buf(),
            depth: MAX_DEPTH,
        };
        let Some(flow) = module_exports(&src, Dialect::from_path(file), &file_str, &mut host)
        else {
            out.declined.push(rel);
            continue;
        };
        let got = flow.config().unwrap_or(ConfigVal::Null);
        let es = canon(&expected);
        let gs = canon(&got);
        if es == gs {
            out.same += 1;
        } else {
            out.different.push((rel, es, gs));
        }
    }
    assert!(
        out.different.is_empty(),
        "config evaluator and value-flow engine disagree on {} files:\n{}",
        out.different.len(),
        out.different
            .iter()
            .map(|(rel, e, g)| format!("{rel}\n  config: {e}\n  flow:   {g}"))
            .collect::<Vec<_>>()
            .join("\n")
    );
    assert!(
        out.declined.is_empty(),
        "value-flow engine declined {} files: {:?}",
        out.declined.len(),
        out.declined
    );
    assert_eq!(
        (out.same, out.different.len(), out.declined.len()),
        (78, 0, 0)
    );
}

#[test]
fn unknown_values_stay_explicit() {
    let src = b"module.exports = { known: 1, calls: makeConfig(), helper: require('./missing') };";
    let mut host = FlowFs {
        dir: PathBuf::from("/r"),
        depth: 1,
    };
    let module =
        module_exports(src, Dialect::JS, "/r/jest.config.js", &mut host).expect("module evaluates");
    let value = module.config().expect("module exports a config");
    let ConfigVal::Obj(o) = value else {
        panic!("expected an object, got {value:?}");
    };
    assert_eq!(o.get("known").map(canon), Some("num(1)".into()));
    assert_eq!(o.get("calls").map(canon), Some("unknown".into()));
    assert_eq!(o.get("helper").map(canon), Some("unknown".into()));
}

struct MemConfig<'a> {
    modules: &'a [(&'static str, &'static str)],
    depth: u32,
}

impl ConfigHost for MemConfig<'_> {
    fn load(&mut self, spec: &str) -> Result<ConfigModule, String> {
        if self.depth == 0 {
            return Err("helper depth".into());
        }
        let (_, src) = self
            .modules
            .iter()
            .find(|(name, _)| *name == spec)
            .ok_or_else(|| "not found".to_string())?;
        let file = format!("/r/{}", spec.trim_start_matches("./"));
        let mut host = MemConfig {
            modules: self.modules,
            depth: self.depth - 1,
        };
        Ok(eval_config(src.as_bytes(), Dialect::JS, &file, &mut host))
    }
}

struct MemFlow<'a> {
    modules: &'a [(&'static str, &'static str)],
    depth: u32,
}

impl ModuleHost for MemFlow<'_> {
    fn load(&mut self, spec: &str) -> Result<ConfigModule, String> {
        if self.depth == 0 {
            return Err("helper depth".into());
        }
        let (_, src) = self
            .modules
            .iter()
            .find(|(name, _)| *name == spec)
            .ok_or_else(|| "not found".to_string())?;
        let file = format!("/r/{}", spec.trim_start_matches("./"));
        let mut host = MemFlow {
            modules: self.modules,
            depth: self.depth - 1,
        };
        module_exports(src.as_bytes(), Dialect::JS, &file, &mut host)
            .ok_or_else(|| "not analyzable".to_string())
    }
}

fn assert_module_matches(src: &str, modules: &[(&'static str, &'static str)]) {
    let mut host = MemConfig { modules, depth: 4 };
    let expected = eval_config(src.as_bytes(), Dialect::JS, "/r/jest.config.js", &mut host)
        .config()
        .unwrap_or(ConfigVal::Null);
    let mut host = MemFlow { modules, depth: 4 };
    let flow = module_exports(src.as_bytes(), Dialect::JS, "/r/jest.config.js", &mut host)
        .expect("value-flow engine evaluates the module");
    let got = flow.config().unwrap_or(ConfigVal::Null);
    assert_eq!(
        canon(&expected),
        canon(&got),
        "config and value-flow disagree for:\n{src}"
    );
}

#[test]
fn synthetic_module_cases_match_eval_config() {
    assert_module_matches("export const testEnvironment = 'node';", &[]);
    assert_module_matches(
        "module.exports = require('next/jest')({})(() => ({ testEnvironment: 'jsdom' }));",
        &[],
    );
    assert_module_matches(
        "module.exports = { testEnvironment: 'node' };\nfunction unused() { module.exports = { \
         testEnvironment: 'jsdom' }; }",
        &[],
    );
    assert_module_matches(
        "const config = { testEnvironment: 'node' };\nexport { config as default };",
        &[],
    );
    let base =
        "export default { testEnvironment: 'base' };\nexport const testMatch = ['**/*.test.ts'];";
    assert_module_matches(
        "export { default } from './base.js';\nexport { testMatch as tests } from './base.js';",
        &[("./base.js", base)],
    );
    assert_module_matches("exports.setup = () => ({ enabled: true });", &[]);
    assert_module_matches(
        "module.exports = { value: \"abc\".replace(\"b\", \"$'\") };",
        &[],
    );
    assert_module_matches(
        "const exports = {};\nexports.testEnvironment = 'jsdom';",
        &[],
    );
    assert_module_matches(
        "module.exports = require('next/jest')({})({ transform: process.env.CI ? { x: 'a' } : { \
         x: 'b' } });",
        &[],
    );
}
