//! Prisma schema scanners: schema folders and the `generator` / `datasource`
//! blocks.
//!
//! Each scanner takes the main schema location (a file or a multi-file folder):
//!
//! | Scanner | Adds |
//! |---|---|
//! | `prisma-schema` | the schema as an input. A folder, a file in a folder named `schema`, or a file using the `prismaSchemaFolder` preview feature makes every `*.prisma` below the folder an input (a membership) |
//! | `prisma-generators` | generator outputs: `output = "…"` relative to the schema file; `prisma-client-js` without `output` writes the packages `@prisma/client` and `.prisma/client` ([`TaskSpec::output_package`]); providers as toolchain, `node ./gen.js` providers as entries; other generators without an `output` are uncertain |
//! | `prisma-env` | `env("X")` names in `datasource` blocks, as env inputs |
//! | `prisma-format` | the schema files as outputs (`prisma format`, `prisma db pull`) |

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
};

use turborepo_trace_core::UncertaintyKind;
use turborepo_trace_frameworks::fsx;

use super::Target;
use crate::{
    recognizers::codegen::config::{dir_of, unknown},
    registry::RecognizeCx,
    spec::{EntryLang, TaskSpec},
};

/// `prisma-schema`.
pub fn scan_schema(_cx: &RecognizeCx<'_>, t: &Target<'_>, out: &mut TaskSpec) {
    let walk = schema_files(&t.path(), Some(out));
    note_truncated(out, &t.path(), walk.truncated);
}

/// `prisma-generators`.
pub fn scan_generators(cx: &RecognizeCx<'_>, t: &Target<'_>, out: &mut TaskSpec) {
    let main = t.path();
    let walk = schema_files(&main, None);
    note_truncated(out, &main, walk.truncated);
    let mut any = false;
    for f in walk.files {
        let Ok(text) = fsx::read_to_string(&f) else {
            continue;
        };
        let dir = dir_of(&f);
        for b in blocks(&text).into_iter().filter(|b| b.kind == "generator") {
            any = true;
            generator(cx, &dir, &b, out);
        }
    }
    if !any {
        // A missing schema or one without generators: the default client location.
        let dir = if fsx::is_dir(&main) {
            main.clone()
        } else {
            dir_of(&main)
        };
        default_client(cx, &dir, out);
    }
}

/// `prisma-env`.
pub fn scan_env(_cx: &RecognizeCx<'_>, t: &Target<'_>, out: &mut TaskSpec) {
    let walk = schema_files(&t.path(), None);
    note_truncated(out, &t.path(), walk.truncated);
    for f in walk.files {
        let Ok(text) = fsx::read_to_string(&f) else {
            continue;
        };
        for b in blocks(&text).into_iter().filter(|b| b.kind == "datasource") {
            for (_, v) in &b.fields {
                if let Some(n) = env_name(v) {
                    out.env.push(n.to_string());
                }
            }
        }
    }
}

/// `prisma-format`.
pub fn scan_format(_cx: &RecognizeCx<'_>, t: &Target<'_>, out: &mut TaskSpec) {
    let walk = schema_files(&t.path(), None);
    note_truncated(out, &t.path(), walk.truncated);
    for f in walk.files {
        out.output(f);
    }
}

/// Directories listed under one schema folder, independent of matching files.
const MAX_SCHEMA_DIRS: usize = 1024;
/// Entries examined under one schema folder.
const MAX_SCHEMA_ENTRIES: usize = 8192;
const MAX_SCHEMA_DEPTH: usize = 8;

struct SchemaWalk {
    files: Vec<PathBuf>,
    truncated: bool,
}

fn note_truncated(out: &mut TaskSpec, main: &Path, truncated: bool) {
    if !truncated {
        return;
    }
    let dir = if fsx::is_dir(main) {
        main.to_path_buf()
    } else {
        dir_of(main)
    };
    unknown(
        out,
        &dir,
        UncertaintyKind::PatternTooBroad,
        "prisma schema walk stopped early",
    );
}

/// The schema files of the main schema location `main`; with `out`, also adds
/// the schema inputs (the file, and a `**/*.prisma` membership for a folder).
fn schema_files(main: &Path, mut out: Option<&mut TaskSpec>) -> SchemaWalk {
    let mut files = Vec::new();
    if fsx::is_dir(main) {
        let truncated = folder(main, out.as_deref_mut(), &mut files);
        return SchemaWalk { files, truncated };
    }
    if let Some(o) = out.as_deref_mut() {
        o.input(main.to_path_buf());
    }
    let text = fsx::read_to_string(main).unwrap_or_default();
    let dir = dir_of(main);
    if dir.file_name().is_some_and(|n| n == "schema") || text.contains("prismaSchemaFolder") {
        let truncated = folder(&dir, out, &mut files);
        if !files.iter().any(|f| f == main) {
            files.push(main.to_path_buf());
        }
        SchemaWalk { files, truncated }
    } else {
        files.push(main.to_path_buf());
        SchemaWalk {
            files,
            truncated: false,
        }
    }
}

/// Every `*.prisma` file below `dir` (except in `migrations`), and the
/// membership. Each canonical directory is listed once. `true` when the walk
/// stopped before the tree was finished; the membership stays.
fn folder(dir: &Path, out: Option<&mut TaskSpec>, files: &mut Vec<PathBuf>) -> bool {
    if let Some(o) = out {
        o.membership(dir.to_path_buf(), "**/*.prisma", "prisma schema folder");
    }
    let mut stack = vec![(dir.to_path_buf(), 0usize)];
    let mut seen = HashSet::new();
    let mut listed = 0usize;
    let mut examined = 0usize;
    let mut truncated = false;
    while let Some((d, depth)) = stack.pop() {
        let id = fsx::realpath(&d).unwrap_or_else(|| fsx::normalize(&d));
        if !seen.insert(id) {
            continue;
        }
        listed += 1;
        if listed > MAX_SCHEMA_DIRS {
            truncated = true;
            break;
        }
        for (p, is_dir) in fsx::read_dir(&d).unwrap_or_default() {
            examined += 1;
            if examined > MAX_SCHEMA_ENTRIES {
                truncated = true;
                break;
            }
            if is_dir {
                let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
                if name == "migrations" {
                    continue;
                }
                if depth + 1 >= MAX_SCHEMA_DEPTH {
                    truncated = true;
                    continue;
                }
                stack.push((p, depth + 1));
            } else if p.extension().is_some_and(|e| e == "prisma") {
                files.push(p);
            }
        }
        if truncated {
            break;
        }
    }
    files.sort();
    truncated
}

fn generator(cx: &RecognizeCx<'_>, dir: &Path, b: &Block, out: &mut TaskSpec) {
    let provider = b
        .get("provider")
        .map(|p| string_value(p).unwrap_or(p).to_string())
        .unwrap_or_default();
    // A generator run as a command (`provider = "node ./gen.js"`).
    if let Some(script) = provider.strip_prefix("node ") {
        out.entry(fsx::join(dir, script.trim()), EntryLang::Js);
    } else if !provider.is_empty()
        && !provider.contains(' ')
        && !matches!(provider.as_str(), "prisma-client-js" | "prisma-client")
    {
        out.tool("npm", provider.clone());
    }
    match b.get("output") {
        Some(o) => match string_value(o) {
            Some(o) => out.output(fsx::join(dir, o)),
            None => unknown(
                out,
                dir,
                UncertaintyKind::EnvDependent,
                format!("prisma generator `{}` output `{o}`", b.name),
            ),
        },
        None if provider == "prisma-client-js" || provider.is_empty() => {
            default_client(cx, dir, out)
        }
        None => unknown(
            out,
            dir,
            UncertaintyKind::GeneratedFile,
            format!(
                "prisma generator `{}` (`{provider}`) has no output and no known default",
                b.name
            ),
        ),
    }
}

/// The default client: the packages `@prisma/client` and `.prisma/client`, as
/// resolved from the task's package, and from the nearest directory above the
/// schema where `@prisma/client` is installed when that is not on the package's
/// resolution path.
fn default_client(cx: &RecognizeCx<'_>, schema_dir: &Path, out: &mut TaskSpec) {
    let mut installed = None;
    let mut d = Some(schema_dir);
    while let Some(x) = d {
        if fsx::is_dir(&x.join("node_modules/@prisma/client")) {
            installed = Some(x.to_path_buf());
            break;
        }
        if x == cx.repo_root {
            break;
        }
        d = x.parent();
    }
    for name in [".prisma/client", "@prisma/client"] {
        out.output_package("npm", name);
        if let Some(i) = &installed
            && !cx.package_root.starts_with(i)
        {
            out.output_package_in("npm", name, i.clone());
        }
    }
}

/// One `generator` or `datasource` block.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Block {
    /// `generator` or `datasource`.
    pub kind: String,
    /// Block name.
    pub name: String,
    /// `key = value` assignments (raw values, quotes kept).
    pub fields: Vec<(String, String)>,
}

impl Block {
    /// The raw value of `key`.
    pub fn get(&self, key: &str) -> Option<&str> {
        self.fields
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }
}

/// The `generator` and `datasource` blocks of a Prisma schema.
pub fn blocks(text: &str) -> Vec<Block> {
    let mut out = Vec::new();
    let mut cur: Option<Block> = None;
    for line in text.lines() {
        let line = strip_comment(line).trim();
        if line.is_empty() {
            continue;
        }
        match &mut cur {
            None => {
                let mut it = line.split_whitespace();
                let kw = it.next().unwrap_or("");
                if matches!(kw, "generator" | "datasource") && line.ends_with('{') {
                    cur = Some(Block {
                        kind: kw.to_string(),
                        name: it.next().unwrap_or("").trim_end_matches('{').to_string(),
                        fields: Vec::new(),
                    });
                }
            }
            Some(b) => {
                if line.starts_with('}') {
                    out.push(cur.take().unwrap_or_default());
                    continue;
                }
                if let Some((k, v)) = line.split_once('=') {
                    b.fields.push((k.trim().to_string(), v.trim().to_string()));
                }
            }
        }
    }
    out
}

fn strip_comment(line: &str) -> &str {
    // `//` outside a string.
    let b = line.as_bytes();
    let mut in_str = false;
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'"' => in_str = !in_str,
            b'\\' if in_str => i += 1,
            b'/' if !in_str && b.get(i + 1) == Some(&b'/') => return &line[..i],
            _ => {}
        }
        i += 1;
    }
    line
}

/// A quoted string value (`"x"` → `x`); `None` for `env("X")` and other
/// expressions.
fn string_value(v: &str) -> Option<&str> {
    let v = v.trim();
    v.strip_prefix('"')
        .and_then(|r| r.strip_suffix('"'))
        .filter(|s| !s.contains('"'))
}

/// `env("X")` → `X`.
fn env_name(v: &str) -> Option<&str> {
    let r = v.trim().strip_prefix("env(")?.strip_suffix(')')?;
    string_value(r)
}

#[cfg(test)]
mod tests {
    use turborepo_trace_frameworks::fsx;

    use super::{schema_files, *};
    use crate::spec::TaskSpec;

    #[test]
    fn parses_blocks() {
        let s = r#"
// comment generator x {
datasource db {
  provider = "postgresql"
  url      = env("DATABASE_URL") // the url
}
generator client {
  provider = "prisma-client-js"
  output   = "../src/generated/client" // "x"
}
model User { id Int @id }
"#;
        let b = blocks(s);
        assert_eq!(b.len(), 2);
        assert_eq!(env_name(b[0].get("url").unwrap()), Some("DATABASE_URL"));
        assert_eq!(
            string_value(b[1].get("output").unwrap()),
            Some("../src/generated/client")
        );
    }

    #[cfg(unix)]
    #[test]
    fn schema_folder_lists_each_file_once_through_a_directory_alias() {
        let root = std::env::temp_dir().join(format!(
            "tt-prisma-alias-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("a.prisma"), "model A { id Int @id }\n").unwrap();
        std::os::unix::fs::symlink(&root, root.join("alias")).unwrap();
        let fs = std::sync::Arc::new(turborepo_trace_core::DirCache::new());
        let mut out = TaskSpec::default();
        let files = fsx::with_fs(&fs, || {
            let walk = schema_files(&root, Some(&mut out));
            assert!(!walk.truncated);
            walk.files
        });
        assert_eq!(files, vec![root.join("a.prisma")]);
        assert!(
            out.memberships
                .iter()
                .any(|m| m.dir == root && m.pattern == "**/*.prisma")
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
