use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    fmt::{self, Write as _},
    fs,
    path::{Path, PathBuf},
};

use syn::{
    Attribute, Field, Fields, GenericArgument, Item, Meta, PathArguments, Token, Type, UseTree,
    Variant, Visibility, punctuated::Punctuated,
};

const MAX_RESOLVE_DEPTH: usize = 16;

#[derive(Debug, Clone)]
pub(crate) struct SourceFile {
    pub crate_name: String,
    pub file: String,
    pub module_path: Vec<String>,
    pub source: String,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct TypeKey {
    pub crate_name: String,
    pub module_path: Vec<String>,
    pub type_name: String,
}

impl fmt::Display for TypeKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.crate_name)?;
        for segment in &self.module_path {
            write!(f, "::{segment}")?;
        }
        write!(f, "::{}", self.type_name)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum DiagnosticDataKind {
    Own,
    Forwarded,
    None,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DiagnosticTypeInfo {
    pub key: TypeKey,
    pub file: String,
    pub is_pub: bool,
    pub is_enum: bool,
    pub data_kind: DiagnosticDataKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MissingDiagnosticForwarding {
    pub file: String,
    pub enum_key: TypeKey,
    pub variant: String,
    pub wrapped_type: String,
    pub resolved_diagnostic: Option<DiagnosticTypeInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NontransparentWrapper {
    pub file: String,
    pub enum_key: TypeKey,
    pub variant: String,
    pub wrapped_type: String,
    pub has_diagnostic_transparent: bool,
    pub resolved_diagnostic: Option<DiagnosticTypeInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BareIoErrorFrom {
    pub file: String,
    pub enum_key: TypeKey,
    pub variant: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CheckPolicy {
    pub enforce_missing_diagnostic_forwarding: bool,
    pub enforce_diagnostic_without_data: bool,
    pub enforce_bare_io_from: bool,
}

impl CheckPolicy {
    pub(crate) const fn report_only() -> Self {
        Self {
            enforce_missing_diagnostic_forwarding: false,
            enforce_diagnostic_without_data: false,
            enforce_bare_io_from: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DiagnosticReport {
    pub files_scanned: usize,
    pub pub_error_diagnostic_enums: usize,
    pub diagnostic_types: Vec<DiagnosticTypeInfo>,
    pub transparent_variants_total: usize,
    pub transparent_without_diagnostic_transparent: usize,
    pub missing_diagnostic_forwarding: Vec<MissingDiagnosticForwarding>,
    pub nontransparent_wrappers: Vec<NontransparentWrapper>,
    pub bare_io_from_variants: Vec<BareIoErrorFrom>,
}

impl DiagnosticReport {
    pub(crate) fn missing_forwarding_to_diagnostic(&self) -> Vec<&MissingDiagnosticForwarding> {
        self.missing_diagnostic_forwarding
            .iter()
            .filter(|finding| finding.resolved_diagnostic.is_some())
            .collect()
    }

    pub(crate) fn missing_forwarding_dropping_data(&self) -> Vec<&MissingDiagnosticForwarding> {
        self.missing_diagnostic_forwarding
            .iter()
            .filter(|finding| {
                finding
                    .resolved_diagnostic
                    .as_ref()
                    .is_some_and(|info| info.data_kind != DiagnosticDataKind::None)
            })
            .collect()
    }

    pub(crate) fn missing_forwarding_empty_diagnostic(&self) -> Vec<&MissingDiagnosticForwarding> {
        self.missing_diagnostic_forwarding
            .iter()
            .filter(|finding| {
                finding
                    .resolved_diagnostic
                    .as_ref()
                    .is_some_and(|info| info.data_kind == DiagnosticDataKind::None)
            })
            .collect()
    }

    pub(crate) fn nontransparent_wrappers_dropping_diagnostics(
        &self,
    ) -> Vec<&NontransparentWrapper> {
        self.nontransparent_wrappers
            .iter()
            .filter(|wrapper| {
                !wrapper.has_diagnostic_transparent
                    && wrapper
                        .resolved_diagnostic
                        .as_ref()
                        .is_some_and(|info| info.data_kind != DiagnosticDataKind::None)
            })
            .collect()
    }

    pub(crate) fn nontransparent_wrappers_forwarding_diagnostics(
        &self,
    ) -> Vec<&NontransparentWrapper> {
        self.nontransparent_wrappers
            .iter()
            .filter(|wrapper| wrapper.has_diagnostic_transparent)
            .collect()
    }

    pub(crate) fn diagnostic_types_without_data(&self) -> Vec<&DiagnosticTypeInfo> {
        self.diagnostic_types
            .iter()
            .filter(|info| info.is_pub && info.data_kind == DiagnosticDataKind::None)
            .collect()
    }

    pub(crate) fn evaluate(&self, policy: CheckPolicy) -> Result<(), String> {
        let mut violations = Vec::new();

        if policy.enforce_missing_diagnostic_forwarding {
            for finding in self.missing_forwarding_to_diagnostic() {
                let kind = finding
                    .resolved_diagnostic
                    .as_ref()
                    .map_or(DiagnosticDataKind::None, |info| info.data_kind);
                violations.push(format!(
                    "missing #[diagnostic(transparent)]: {}::{} wraps {} [{:?}] ({})",
                    finding.enum_key, finding.variant, finding.wrapped_type, kind, finding.file
                ));
            }
        }

        if policy.enforce_diagnostic_without_data {
            for info in self.diagnostic_types_without_data() {
                violations.push(format!(
                    "Diagnostic type without diagnostic data: {} ({})",
                    info.key, info.file
                ));
            }
        }

        if policy.enforce_bare_io_from {
            for finding in &self.bare_io_from_variants {
                violations.push(format!(
                    "bare #[from] io::Error in pub error enum: {}::{} ({})",
                    finding.enum_key, finding.variant, finding.file
                ));
            }
        }

        if violations.is_empty() {
            Ok(())
        } else {
            Err(format!(
                "Diagnostic policy check failed with {} violation(s):\n{}",
                violations.len(),
                violations.join("\n")
            ))
        }
    }

    pub(crate) fn format_summary(&self) -> String {
        let mut out = String::new();
        let own_count = self
            .diagnostic_types
            .iter()
            .filter(|info| info.data_kind == DiagnosticDataKind::Own)
            .count();
        let forwarded_count = self
            .diagnostic_types
            .iter()
            .filter(|info| info.data_kind == DiagnosticDataKind::Forwarded)
            .count();
        let none_count = self
            .diagnostic_types
            .iter()
            .filter(|info| info.data_kind == DiagnosticDataKind::None)
            .count();

        let to_diagnostic = self.missing_forwarding_to_diagnostic();
        let dropping_data = self.missing_forwarding_dropping_data();
        let empty_diagnostic = self.missing_forwarding_empty_diagnostic();
        let nontransparent_dropping = self.nontransparent_wrappers_dropping_diagnostics();
        let nontransparent_forwarding = self.nontransparent_wrappers_forwarding_diagnostics();
        let pub_without_data = self.diagnostic_types_without_data();

        let _ = writeln!(out, "=== Workspace Diagnostic Checker Report ===");
        let _ = writeln!(out, "Files scanned: {}", self.files_scanned);
        let _ = writeln!(
            out,
            "Public Error + Diagnostic enums: {}",
            self.pub_error_diagnostic_enums
        );
        let _ = writeln!(
            out,
            "Diagnostic types: {} total ({} Own, {} Forwarded, {} None; {} pub without data)",
            self.diagnostic_types.len(),
            own_count,
            forwarded_count,
            none_count,
            pub_without_data.len()
        );
        let _ = writeln!(
            out,
            "Transparent error variants: {} total, {} without #[diagnostic(transparent)]",
            self.transparent_variants_total, self.transparent_without_diagnostic_transparent
        );
        let _ = writeln!(
            out,
            "Missing diagnostic forwarding: {} total ({} wrapping Diagnostic, {} dropping data, \
             {} wrapping empty Diagnostic)",
            self.missing_diagnostic_forwarding.len(),
            to_diagnostic.len(),
            dropping_data.len(),
            empty_diagnostic.len()
        );
        let _ = writeln!(
            out,
            "Nontransparent wrappers: {} total ({} dropping diagnostics, {} forwarding \
             diagnostics)",
            self.nontransparent_wrappers.len(),
            nontransparent_dropping.len(),
            nontransparent_forwarding.len()
        );
        let _ = writeln!(
            out,
            "Bare #[from] io::Error in pub error enums: {}",
            self.bare_io_from_variants.len()
        );

        if !dropping_data.is_empty() {
            let _ = writeln!(
                out,
                "\n--- Missing #[diagnostic(transparent)] dropping diagnostic data ({}) ---",
                dropping_data.len()
            );
            for finding in &dropping_data {
                let target = finding
                    .resolved_diagnostic
                    .as_ref()
                    .map(|info| format!("{} [{:?}]", info.key, info.data_kind))
                    .unwrap_or_else(|| finding.wrapped_type.clone());
                let _ = writeln!(
                    out,
                    "  - {}::{} wraps {} ({})",
                    finding.enum_key, finding.variant, target, finding.file
                );
            }
        }

        if !empty_diagnostic.is_empty() {
            let _ = writeln!(
                out,
                "\n--- Missing #[diagnostic(transparent)] wrapping empty Diagnostic ({}) ---",
                empty_diagnostic.len()
            );
            for finding in &empty_diagnostic {
                let target = finding
                    .resolved_diagnostic
                    .as_ref()
                    .map(|info| info.key.to_string())
                    .unwrap_or_else(|| finding.wrapped_type.clone());
                let _ = writeln!(
                    out,
                    "  - {}::{} wraps {} ({})",
                    finding.enum_key, finding.variant, target, finding.file
                );
            }
        }

        if !nontransparent_dropping.is_empty() {
            let _ = writeln!(
                out,
                "\n--- Nontransparent wrappers dropping diagnostics ({}) ---",
                nontransparent_dropping.len()
            );
            for wrapper in &nontransparent_dropping {
                let target = wrapper
                    .resolved_diagnostic
                    .as_ref()
                    .map(|info| format!("{} [{:?}]", info.key, info.data_kind))
                    .unwrap_or_else(|| wrapper.wrapped_type.clone());
                let _ = writeln!(
                    out,
                    "  - {}::{} wraps {} ({})",
                    wrapper.enum_key, wrapper.variant, target, wrapper.file
                );
            }
        }

        if !pub_without_data.is_empty() {
            let _ = writeln!(
                out,
                "\n--- Public Diagnostic types without diagnostic data ({}) ---",
                pub_without_data.len()
            );
            for info in &pub_without_data {
                let _ = writeln!(out, "  - {} ({})", info.key, info.file);
            }
        }

        if !self.bare_io_from_variants.is_empty() {
            let _ = writeln!(
                out,
                "\n--- Bare #[from] io::Error in pub error enums ({}) ---",
                self.bare_io_from_variants.len()
            );
            for finding in &self.bare_io_from_variants {
                let _ = writeln!(
                    out,
                    "  - {}::{} ({})",
                    finding.enum_key, finding.variant, finding.file
                );
            }
        }

        out
    }
}

pub(crate) fn check_workspace(workspace_root: &Path) -> Result<DiagnosticReport, String> {
    let members = discover_workspace_members(workspace_root)?;
    let mut parsed_sources = Vec::new();

    for member_dir in members {
        let manifest_path = member_dir.join("Cargo.toml");
        let manifest_text = fs::read_to_string(&manifest_path)
            .map_err(|err| format!("failed to read {}: {err}", manifest_path.display()))?;
        let Some(crate_name) = parse_crate_name(&manifest_text) else {
            continue;
        };

        let src_dir = member_dir.join("src");
        if !src_dir.is_dir() {
            continue;
        }

        let candidate_files = collect_non_test_rs_files(&src_dir)?;
        let mut parsed_files = Vec::with_capacity(candidate_files.len());
        let mut excluded_files = BTreeSet::new();
        let mut excluded_dirs = BTreeSet::new();

        for path in candidate_files {
            let source = fs::read_to_string(&path)
                .map_err(|err| format!("failed to read {}: {err}", path.display()))?;
            let ast = syn::parse_file(&source)
                .map_err(|err| format!("failed to parse {}: {err}", path.display()))?;
            collect_cfg_test_mod_exclusions(
                &path,
                &ast.items,
                &mut excluded_files,
                &mut excluded_dirs,
            );
            parsed_files.push((path, source, ast));
        }

        for (path, source, ast) in parsed_files {
            if excluded_files.contains(&path)
                || excluded_dirs.iter().any(|dir| path.starts_with(dir))
            {
                continue;
            }
            let rel_to_src = path.strip_prefix(&src_dir).map_err(|err| {
                format!(
                    "failed to compute src-relative path for {}: {err}",
                    path.display()
                )
            })?;
            let module_path = module_path_from_src_relative(rel_to_src);
            let rel_to_root = path
                .strip_prefix(workspace_root)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");

            parsed_sources.push((
                SourceFile {
                    crate_name: crate_name.clone(),
                    file: rel_to_root,
                    module_path,
                    source,
                },
                ast,
            ));
        }
    }

    Ok(check_parsed_sources(&parsed_sources))
}

pub(crate) fn check_sources(sources: &[SourceFile]) -> Result<DiagnosticReport, String> {
    let mut parsed_sources = Vec::with_capacity(sources.len());
    for src in sources {
        let ast = syn::parse_file(&src.source)
            .map_err(|err| format!("failed to parse {}: {err}", src.file))?;
        parsed_sources.push((src.clone(), ast));
    }
    Ok(check_parsed_sources(&parsed_sources))
}

fn check_parsed_sources(parsed_sources: &[(SourceFile, syn::File)]) -> DiagnosticReport {
    let mut known_crates =
        BTreeSet::from(["std".to_string(), "core".to_string(), "alloc".to_string()]);
    for (src, _) in parsed_sources {
        known_crates.insert(src.crate_name.clone());
    }

    let mut index = WorkspaceIndex::new(known_crates);

    for (src, _) in parsed_sources {
        index.register_file_module(&src.crate_name, &src.module_path);
    }

    for (src, ast) in parsed_sources {
        index.collect_module_items(&src.crate_name, &src.module_path, &src.file, &ast.items);
    }

    index.finalize_imports();
    index.apply_manual_diagnostic_impls();
    index.propagate_diagnostic_forwarding();

    index.build_report(parsed_sources.len())
}

fn discover_workspace_members(workspace_root: &Path) -> Result<Vec<PathBuf>, String> {
    let root_manifest_path = workspace_root.join("Cargo.toml");
    let root_manifest = fs::read_to_string(&root_manifest_path)
        .map_err(|err| format!("failed to read {}: {err}", root_manifest_path.display()))?;
    let patterns = parse_workspace_members(&root_manifest)?;

    let mut member_dirs = BTreeSet::new();
    for pattern in patterns {
        if pattern.contains('*') {
            let (parent_rel, glob_name) = match pattern.rsplit_once('/') {
                Some((parent, name)) => (parent, name),
                None => ("", pattern.as_str()),
            };
            let parent_dir = if parent_rel.is_empty() {
                workspace_root.to_path_buf()
            } else {
                workspace_root.join(parent_rel)
            };
            if !parent_dir.is_dir() {
                continue;
            }
            let entries = fs::read_dir(&parent_dir)
                .map_err(|err| format!("failed to read {}: {err}", parent_dir.display()))?;
            for entry in entries {
                let entry = entry.map_err(|err| {
                    format!("failed to read entry in {}: {err}", parent_dir.display())
                })?;
                let path = entry.path();
                if !path.is_dir() || !path.join("Cargo.toml").is_file() {
                    continue;
                }
                let Some(dir_name) = path.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                if matches_simple_glob(glob_name, dir_name) {
                    member_dirs.insert(path);
                }
            }
        } else {
            let path = workspace_root.join(&pattern);
            if path.is_dir() && path.join("Cargo.toml").is_file() {
                member_dirs.insert(path);
            }
        }
    }

    Ok(member_dirs.into_iter().collect())
}

fn parse_workspace_members(manifest: &str) -> Result<Vec<String>, String> {
    let mut in_workspace = false;
    let mut collecting_members = false;
    let mut array_buf = String::new();

    for raw_line in manifest.lines() {
        let line = strip_toml_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') && !collecting_members {
            in_workspace = line == "[workspace]";
            continue;
        }
        if !in_workspace {
            continue;
        }
        if !collecting_members {
            if let Some(rest) = line.strip_prefix("members") {
                let rest = rest.trim_start();
                if let Some(after_eq) = rest.strip_prefix('=') {
                    let after_eq = after_eq.trim();
                    array_buf.push_str(after_eq);
                    if after_eq.contains(']') {
                        break;
                    }
                    collecting_members = true;
                }
            }
        } else {
            array_buf.push(' ');
            array_buf.push_str(line);
            if line.contains(']') {
                break;
            }
        }
    }

    let Some(start) = array_buf.find('[') else {
        return Err("root Cargo.toml does not declare [workspace] members".to_string());
    };
    let Some(end) = array_buf[start..].find(']') else {
        return Err("unterminated [workspace] members array in root Cargo.toml".to_string());
    };
    let inner = &array_buf[start + 1..start + end];

    let mut members = Vec::new();
    for item in inner.split(',') {
        let trimmed = item.trim();
        if let Some(unquoted) = unquote_toml_string(trimmed) {
            members.push(unquoted);
        }
    }
    Ok(members)
}

fn parse_crate_name(manifest: &str) -> Option<String> {
    let mut section = "";
    let mut package_name = None;
    let mut lib_name = None;

    for raw_line in manifest.lines() {
        let line = strip_toml_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') {
            section = line;
            continue;
        }
        if section != "[package]" && section != "[lib]" {
            continue;
        }
        let Some(rest) = line.strip_prefix("name") else {
            continue;
        };
        let rest = rest.trim_start();
        let Some(after_eq) = rest.strip_prefix('=') else {
            continue;
        };
        if let Some(value) = unquote_toml_string(after_eq.trim()) {
            let normalized = value.replace('-', "_");
            if section == "[lib]" {
                lib_name = Some(normalized);
            } else {
                package_name = Some(normalized);
            }
        }
    }

    lib_name.or(package_name)
}

fn strip_toml_comment(line: &str) -> &str {
    let mut in_double_quotes = false;
    let mut in_single_quotes = false;
    let mut escaped = false;

    for (idx, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_double_quotes => escaped = true,
            '"' if !in_single_quotes => in_double_quotes = !in_double_quotes,
            '\'' if !in_double_quotes => in_single_quotes = !in_single_quotes,
            '#' if !in_double_quotes && !in_single_quotes => return &line[..idx],
            _ => {}
        }
    }
    line
}

fn unquote_toml_string(raw: &str) -> Option<String> {
    if raw.len() >= 2
        && ((raw.starts_with('"') && raw.ends_with('"'))
            || (raw.starts_with('\'') && raw.ends_with('\'')))
    {
        Some(raw[1..raw.len() - 1].to_string())
    } else {
        None
    }
}

fn matches_simple_glob(pattern: &str, text: &str) -> bool {
    let parts: Vec<&str> = pattern.split('*').collect();
    if parts.len() == 1 {
        return pattern == text;
    }

    let mut remaining = text;
    if let Some(first) = parts.first()
        && !first.is_empty()
    {
        let Some(after) = remaining.strip_prefix(first) else {
            return false;
        };
        remaining = after;
    }
    if let Some(last) = parts.last()
        && !last.is_empty()
    {
        let Some(before) = remaining.strip_suffix(last) else {
            return false;
        };
        remaining = before;
    }
    for middle in &parts[1..parts.len() - 1] {
        if middle.is_empty() {
            continue;
        }
        let Some(pos) = remaining.find(middle) else {
            return false;
        };
        remaining = &remaining[pos + middle.len()..];
    }
    true
}

fn collect_non_test_rs_files(src_dir: &Path) -> Result<Vec<PathBuf>, String> {
    let mut files = Vec::new();
    walk_rs_files(src_dir, src_dir, &mut files)?;
    files.sort();
    Ok(files)
}

fn walk_rs_files(src_root: &Path, dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
    let entries =
        fs::read_dir(dir).map_err(|err| format!("failed to read {}: {err}", dir.display()))?;
    for entry in entries {
        let entry =
            entry.map_err(|err| format!("failed to read entry in {}: {err}", dir.display()))?;
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if path.is_dir() {
            if name == "tests" {
                continue;
            }
            walk_rs_files(src_root, &path, out)?;
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            if is_test_filename(name) {
                continue;
            }
            if let Ok(rel) = path.strip_prefix(src_root)
                && rel
                    .components()
                    .any(|comp| comp.as_os_str().to_str() == Some("tests"))
            {
                continue;
            }
            out.push(path);
        }
    }
    Ok(())
}

fn is_test_filename(name: &str) -> bool {
    name == "tests.rs" || name.ends_with("_test.rs") || name.ends_with("_tests.rs")
}

fn collect_cfg_test_mod_exclusions(
    decl_file: &Path,
    items: &[Item],
    excluded_files: &mut BTreeSet<PathBuf>,
    excluded_dirs: &mut BTreeSet<PathBuf>,
) {
    let Some(base_dir) = child_module_base_dir(decl_file) else {
        return;
    };
    for item in items {
        let Item::Mod(item_mod) = item else {
            continue;
        };
        if item_mod.content.is_some() {
            continue;
        }
        if !is_cfg_test(&item_mod.attrs) {
            continue;
        }
        if let Some(explicit_path) = extract_path_attr(&item_mod.attrs) {
            if let Some(parent) = decl_file.parent() {
                excluded_files.insert(parent.join(explicit_path));
            }
            continue;
        }
        let mod_name = item_mod.ident.to_string();
        excluded_files.insert(base_dir.join(format!("{mod_name}.rs")));
        excluded_dirs.insert(base_dir.join(mod_name));
    }
}

fn child_module_base_dir(decl_file: &Path) -> Option<PathBuf> {
    let parent = decl_file.parent()?;
    let stem = decl_file.file_stem()?.to_str()?;
    if matches!(stem, "lib" | "main" | "mod") {
        Some(parent.to_path_buf())
    } else {
        Some(parent.join(stem))
    }
}

fn extract_path_attr(attrs: &[Attribute]) -> Option<String> {
    for meta in flatten_metas(attrs) {
        if let Meta::NameValue(nv) = meta
            && nv.path.is_ident("path")
            && let syn::Expr::Lit(expr_lit) = nv.value
            && let syn::Lit::Str(lit_str) = expr_lit.lit
        {
            return Some(lit_str.value());
        }
    }
    None
}

fn module_path_from_src_relative(rel_to_src: &Path) -> Vec<String> {
    let mut segments: Vec<String> = rel_to_src
        .components()
        .filter_map(|comp| comp.as_os_str().to_str().map(ToOwned::to_owned))
        .collect();
    let Some(last) = segments.pop() else {
        return Vec::new();
    };
    let stem = last.strip_suffix(".rs").unwrap_or(&last);
    if !matches!(stem, "lib" | "main" | "mod") {
        segments.push(stem.to_string());
    }
    segments
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct ModuleKey {
    crate_name: String,
    module_path: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExportVis {
    Public,
    Restricted,
}

#[derive(Debug, Clone)]
struct RawUseEntry {
    leading_colon: bool,
    segments: Vec<String>,
    binding: RawUseBinding,
    export_vis: Option<ExportVis>,
}

#[derive(Debug, Clone)]
enum RawUseBinding {
    Named(String),
    Glob,
}

#[derive(Debug, Clone)]
struct ReexportEntry {
    target: Vec<String>,
    vis: ExportVis,
}

#[derive(Debug, Clone)]
struct TypeAliasEntry {
    leading_colon: bool,
    segments: Vec<String>,
}

#[derive(Debug, Default)]
struct ModuleData {
    child_modules: BTreeSet<String>,
    local_types: BTreeSet<String>,
    raw_uses: Vec<RawUseEntry>,
    imports: BTreeMap<String, Vec<String>>,
    glob_imports: Vec<Vec<String>>,
    reexports: BTreeMap<String, ReexportEntry>,
    glob_reexports: Vec<(Vec<String>, ExportVis)>,
    type_aliases: BTreeMap<String, TypeAliasEntry>,
}

#[derive(Debug, Clone)]
struct TypeDefMeta {
    file: String,
    is_pub: bool,
    is_enum: bool,
}

#[derive(Debug, Clone)]
struct RawTypeRef {
    module: ModuleKey,
    leading_colon: bool,
    segments: Vec<String>,
}

#[derive(Debug, Clone)]
struct ManualDiagnosticImpl {
    module: ModuleKey,
    file: String,
    target_leading_colon: bool,
    target_segments: Vec<String>,
}

#[derive(Debug, Clone)]
struct ForwardingEdge {
    source: TypeKey,
    target: RawTypeRef,
}

#[derive(Debug, Clone)]
struct PendingMissingForwarding {
    file: String,
    enum_key: TypeKey,
    variant: String,
    wrapped_type: String,
    wrapped_ref: Option<RawTypeRef>,
}

#[derive(Debug, Clone)]
struct PendingNontransparentWrapper {
    file: String,
    enum_key: TypeKey,
    variant: String,
    wrapped_type: String,
    has_diagnostic_transparent: bool,
    wrapped_ref: Option<RawTypeRef>,
}

#[derive(Debug, Clone)]
struct PendingFromField {
    file: String,
    enum_key: TypeKey,
    variant: String,
    wrapped_ref: RawTypeRef,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ResolvedTarget {
    WorkspaceType(TypeKey),
    StdIoError,
    External(Vec<String>),
}

struct WorkspaceIndex {
    known_crates: BTreeSet<String>,
    modules: BTreeMap<ModuleKey, ModuleData>,
    all_type_defs: BTreeMap<TypeKey, TypeDefMeta>,
    diagnostic_types: BTreeMap<TypeKey, DiagnosticTypeInfo>,
    manual_impls: Vec<ManualDiagnosticImpl>,
    forwarding_edges: Vec<ForwardingEdge>,
    pub_error_diagnostic_enums: usize,
    transparent_variants_total: usize,
    transparent_without_diagnostic_transparent: usize,
    pending_missing_forwarding: Vec<PendingMissingForwarding>,
    pending_nontransparent_wrappers: Vec<PendingNontransparentWrapper>,
    pending_pub_error_from_fields: Vec<PendingFromField>,
}

impl WorkspaceIndex {
    fn new(known_crates: BTreeSet<String>) -> Self {
        Self {
            known_crates,
            modules: BTreeMap::new(),
            all_type_defs: BTreeMap::new(),
            diagnostic_types: BTreeMap::new(),
            manual_impls: Vec::new(),
            forwarding_edges: Vec::new(),
            pub_error_diagnostic_enums: 0,
            transparent_variants_total: 0,
            transparent_without_diagnostic_transparent: 0,
            pending_missing_forwarding: Vec::new(),
            pending_nontransparent_wrappers: Vec::new(),
            pending_pub_error_from_fields: Vec::new(),
        }
    }

    fn register_file_module(&mut self, crate_name: &str, module_path: &[String]) {
        self.modules
            .entry(ModuleKey {
                crate_name: crate_name.to_string(),
                module_path: module_path.to_vec(),
            })
            .or_default();

        for depth in 0..module_path.len() {
            let parent_key = ModuleKey {
                crate_name: crate_name.to_string(),
                module_path: module_path[..depth].to_vec(),
            };
            self.modules
                .entry(parent_key)
                .or_default()
                .child_modules
                .insert(module_path[depth].clone());
        }
    }

    fn collect_module_items(
        &mut self,
        crate_name: &str,
        module_path: &[String],
        file: &str,
        items: &[Item],
    ) {
        let mod_key = ModuleKey {
            crate_name: crate_name.to_string(),
            module_path: module_path.to_vec(),
        };
        self.modules.entry(mod_key.clone()).or_default();

        for item in items {
            match item {
                Item::Mod(item_mod) => {
                    if is_cfg_test(&item_mod.attrs) {
                        continue;
                    }
                    let child_name = item_mod.ident.to_string();
                    self.modules
                        .entry(mod_key.clone())
                        .or_default()
                        .child_modules
                        .insert(child_name.clone());
                    if let Some((_, inner_items)) = &item_mod.content {
                        let mut child_path = module_path.to_vec();
                        child_path.push(child_name);
                        self.collect_module_items(crate_name, &child_path, file, inner_items);
                    }
                }
                Item::Use(item_use) => {
                    if is_cfg_test(&item_use.attrs) {
                        continue;
                    }
                    let export_vis = export_visibility(&item_use.vis);
                    let mut raw_entries = Vec::new();
                    flatten_use_tree(
                        &item_use.tree,
                        item_use.leading_colon.is_some(),
                        &mut Vec::new(),
                        export_vis,
                        &mut raw_entries,
                    );
                    self.modules
                        .entry(mod_key.clone())
                        .or_default()
                        .raw_uses
                        .extend(raw_entries);
                }
                Item::Type(item_type) => {
                    if is_cfg_test(&item_type.attrs) {
                        continue;
                    }
                    let alias_name = item_type.ident.to_string();
                    let mod_data = self.modules.entry(mod_key.clone()).or_default();
                    mod_data.local_types.insert(alias_name.clone());
                    if let Some((leading_colon, segments)) =
                        extract_unwrapped_type_path(&item_type.ty)
                    {
                        mod_data.type_aliases.insert(
                            alias_name,
                            TypeAliasEntry {
                                leading_colon,
                                segments,
                            },
                        );
                    }
                }
                Item::Struct(item_struct) => {
                    if is_cfg_test(&item_struct.attrs) {
                        continue;
                    }
                    let type_name = item_struct.ident.to_string();
                    self.modules
                        .entry(mod_key.clone())
                        .or_default()
                        .local_types
                        .insert(type_name.clone());
                    let key = TypeKey {
                        crate_name: crate_name.to_string(),
                        module_path: module_path.to_vec(),
                        type_name,
                    };
                    let is_pub = matches!(item_struct.vis, Visibility::Public(_));
                    self.all_type_defs.insert(
                        key,
                        TypeDefMeta {
                            file: file.to_string(),
                            is_pub,
                            is_enum: false,
                        },
                    );
                }
                Item::Enum(item_enum) => {
                    if is_cfg_test(&item_enum.attrs) {
                        continue;
                    }
                    let type_name = item_enum.ident.to_string();
                    self.modules
                        .entry(mod_key.clone())
                        .or_default()
                        .local_types
                        .insert(type_name.clone());
                    let key = TypeKey {
                        crate_name: crate_name.to_string(),
                        module_path: module_path.to_vec(),
                        type_name,
                    };
                    let is_pub = matches!(item_enum.vis, Visibility::Public(_));
                    self.all_type_defs.insert(
                        key,
                        TypeDefMeta {
                            file: file.to_string(),
                            is_pub,
                            is_enum: true,
                        },
                    );
                }
                _ => {}
            }
        }

        let bare_diagnostic_is_non_miette = self.bare_diagnostic_imported_from_non_miette(&mod_key);
        let thiserror_error_aliases = self.thiserror_error_derive_aliases(&mod_key);

        for item in items {
            match item {
                Item::Struct(item_struct) => {
                    if is_cfg_test(&item_struct.attrs) {
                        continue;
                    }
                    let metas = flatten_metas(&item_struct.attrs);
                    if !has_derive_diagnostic(&metas, bare_diagnostic_is_non_miette) {
                        continue;
                    }
                    let key = TypeKey {
                        crate_name: crate_name.to_string(),
                        module_path: module_path.to_vec(),
                        type_name: item_struct.ident.to_string(),
                    };
                    let is_pub = matches!(item_struct.vis, Visibility::Public(_));
                    let has_own = has_own_diagnostic_meta(&metas)
                        || fields_have_miette_attr(&item_struct.fields);
                    let data_kind = if has_own {
                        DiagnosticDataKind::Own
                    } else {
                        DiagnosticDataKind::None
                    };
                    self.record_diagnostic_type(DiagnosticTypeInfo {
                        key: key.clone(),
                        file: file.to_string(),
                        is_pub,
                        is_enum: false,
                        data_kind,
                    });

                    if has_diagnostic_transparent(&metas)
                        && let Some(field) = select_wrapped_field(&item_struct.fields)
                        && let Some((leading_colon, segments)) =
                            extract_unwrapped_type_path(&field.ty)
                    {
                        self.forwarding_edges.push(ForwardingEdge {
                            source: key,
                            target: RawTypeRef {
                                module: mod_key.clone(),
                                leading_colon,
                                segments,
                            },
                        });
                    }
                }
                Item::Enum(item_enum) => {
                    if is_cfg_test(&item_enum.attrs) {
                        continue;
                    }
                    let enum_metas = flatten_metas(&item_enum.attrs);
                    let derives_error = has_derive_error(&enum_metas, &thiserror_error_aliases);
                    let derives_diagnostic =
                        has_derive_diagnostic(&enum_metas, bare_diagnostic_is_non_miette);
                    let is_pub = matches!(item_enum.vis, Visibility::Public(_));

                    let enum_key = TypeKey {
                        crate_name: crate_name.to_string(),
                        module_path: module_path.to_vec(),
                        type_name: item_enum.ident.to_string(),
                    };

                    if is_pub && derives_error {
                        for variant in &item_enum.variants {
                            if is_cfg_test(&variant.attrs) {
                                continue;
                            }
                            for field in &variant.fields {
                                if is_cfg_test(&field.attrs) {
                                    continue;
                                }
                                let field_metas = flatten_metas(&field.attrs);
                                if has_from_attr(&field_metas)
                                    && let Some((leading_colon, segments)) =
                                        extract_unwrapped_type_path(&field.ty)
                                {
                                    self.pending_pub_error_from_fields.push(PendingFromField {
                                        file: file.to_string(),
                                        enum_key: enum_key.clone(),
                                        variant: variant.ident.to_string(),
                                        wrapped_ref: RawTypeRef {
                                            module: mod_key.clone(),
                                            leading_colon,
                                            segments,
                                        },
                                    });
                                }
                            }
                        }
                    }

                    if !derives_diagnostic {
                        continue;
                    }

                    if is_pub && derives_error {
                        self.pub_error_diagnostic_enums += 1;
                    }

                    let enum_error_transparent = has_error_transparent(&enum_metas);
                    let enum_diag_transparent = has_diagnostic_transparent(&enum_metas);
                    let mut enum_has_own_data = has_own_diagnostic_meta(&enum_metas);

                    for variant in &item_enum.variants {
                        if is_cfg_test(&variant.attrs) {
                            continue;
                        }
                        let variant_metas = flatten_metas(&variant.attrs);
                        let variant_has_own = has_own_diagnostic_meta(&variant_metas)
                            || fields_have_miette_attr(&variant.fields);
                        if variant_has_own {
                            enum_has_own_data = true;
                        }

                        let is_error_transparent =
                            enum_error_transparent || has_error_transparent(&variant_metas);
                        let is_diag_transparent =
                            enum_diag_transparent || has_diagnostic_transparent(&variant_metas);

                        if is_diag_transparent
                            && let Some(field) = select_wrapped_field(&variant.fields)
                            && let Some((leading_colon, segments)) =
                                extract_unwrapped_type_path(&field.ty)
                        {
                            self.forwarding_edges.push(ForwardingEdge {
                                source: enum_key.clone(),
                                target: RawTypeRef {
                                    module: mod_key.clone(),
                                    leading_colon,
                                    segments,
                                },
                            });
                        }

                        if !derives_error {
                            continue;
                        }

                        if is_error_transparent {
                            self.transparent_variants_total += 1;
                            if !is_diag_transparent {
                                self.transparent_without_diagnostic_transparent += 1;
                                if !variant_has_own {
                                    let (wrapped_type, wrapped_ref) =
                                        extract_variant_wrapped_type(variant, &mod_key);
                                    self.pending_missing_forwarding.push(
                                        PendingMissingForwarding {
                                            file: file.to_string(),
                                            enum_key: enum_key.clone(),
                                            variant: variant.ident.to_string(),
                                            wrapped_type,
                                            wrapped_ref,
                                        },
                                    );
                                }
                            }
                        } else if let Some(field) = select_from_or_source_field(&variant.fields) {
                            let wrapped_type = format_type(&field.ty);
                            let wrapped_ref = extract_unwrapped_type_path(&field.ty).map(
                                |(leading_colon, segments)| RawTypeRef {
                                    module: mod_key.clone(),
                                    leading_colon,
                                    segments,
                                },
                            );
                            self.pending_nontransparent_wrappers.push(
                                PendingNontransparentWrapper {
                                    file: file.to_string(),
                                    enum_key: enum_key.clone(),
                                    variant: variant.ident.to_string(),
                                    wrapped_type,
                                    has_diagnostic_transparent: is_diag_transparent,
                                    wrapped_ref,
                                },
                            );
                        }
                    }

                    let data_kind = if enum_has_own_data {
                        DiagnosticDataKind::Own
                    } else {
                        DiagnosticDataKind::None
                    };
                    self.record_diagnostic_type(DiagnosticTypeInfo {
                        key: enum_key,
                        file: file.to_string(),
                        is_pub,
                        is_enum: true,
                        data_kind,
                    });
                }
                Item::Impl(item_impl) => {
                    if is_cfg_test(&item_impl.attrs) {
                        continue;
                    }
                    let Some((_, trait_path, _)) = &item_impl.trait_ else {
                        continue;
                    };
                    if !is_miette_diagnostic_path(trait_path, bare_diagnostic_is_non_miette) {
                        continue;
                    }
                    if let Some((target_leading_colon, target_segments)) =
                        extract_unwrapped_type_path(&item_impl.self_ty)
                    {
                        self.manual_impls.push(ManualDiagnosticImpl {
                            module: mod_key.clone(),
                            file: file.to_string(),
                            target_leading_colon,
                            target_segments,
                        });
                    }
                }
                _ => {}
            }
        }
    }

    fn thiserror_error_derive_aliases(&self, mod_key: &ModuleKey) -> BTreeSet<String> {
        let Some(mod_data) = self.modules.get(mod_key) else {
            return BTreeSet::new();
        };
        mod_data
            .raw_uses
            .iter()
            .filter_map(|entry| {
                let RawUseBinding::Named(name) = &entry.binding else {
                    return None;
                };
                if name == "Error" {
                    return None;
                }
                let segments: Vec<&str> = entry.segments.iter().map(String::as_str).collect();
                matches!(segments.as_slice(), ["thiserror", "Error"]).then(|| name.clone())
            })
            .collect()
    }

    fn bare_diagnostic_imported_from_non_miette(&self, mod_key: &ModuleKey) -> bool {
        let Some(mod_data) = self.modules.get(mod_key) else {
            return false;
        };
        let mut saw_miette = false;
        let mut saw_other = false;
        for entry in &mod_data.raw_uses {
            let RawUseBinding::Named(name) = &entry.binding else {
                continue;
            };
            if name != "Diagnostic" {
                continue;
            }
            if entry.segments.first().map(String::as_str) == Some("miette") {
                saw_miette = true;
            } else {
                saw_other = true;
            }
        }
        saw_other && !saw_miette
    }

    fn record_diagnostic_type(&mut self, info: DiagnosticTypeInfo) {
        match self.diagnostic_types.get_mut(&info.key) {
            Some(existing) => {
                if info.data_kind == DiagnosticDataKind::Own {
                    existing.data_kind = DiagnosticDataKind::Own;
                }
                existing.is_pub |= info.is_pub;
            }
            None => {
                self.diagnostic_types.insert(info.key.clone(), info);
            }
        }
    }

    fn finalize_imports(&mut self) {
        let mod_keys: Vec<ModuleKey> = self.modules.keys().cloned().collect();
        for mod_key in mod_keys {
            let (raw_uses, child_modules) = match self.modules.get(&mod_key) {
                Some(data) => (data.raw_uses.clone(), data.child_modules.clone()),
                None => continue,
            };

            let mut imports = BTreeMap::new();
            let mut glob_imports = Vec::new();
            let mut reexports = BTreeMap::new();
            let mut glob_reexports = Vec::new();

            let mut deferred = Vec::new();
            for entry in raw_uses {
                if let Some(canonical) = self.canonicalize_use_path(
                    &mod_key,
                    &child_modules,
                    &imports,
                    entry.leading_colon,
                    &entry.segments,
                    false,
                ) {
                    apply_resolved_use(
                        canonical,
                        entry.binding,
                        entry.export_vis,
                        &mut imports,
                        &mut glob_imports,
                        &mut reexports,
                        &mut glob_reexports,
                    );
                } else {
                    deferred.push(entry);
                }
            }

            // Second pass handles `use alias::Item;` where `alias` comes from another `use`
            // in this module.
            for entry in deferred {
                if let Some(canonical) = self.canonicalize_use_path(
                    &mod_key,
                    &child_modules,
                    &imports,
                    entry.leading_colon,
                    &entry.segments,
                    true,
                ) {
                    apply_resolved_use(
                        canonical,
                        entry.binding,
                        entry.export_vis,
                        &mut imports,
                        &mut glob_imports,
                        &mut reexports,
                        &mut glob_reexports,
                    );
                }
            }

            if let Some(data) = self.modules.get_mut(&mod_key) {
                data.imports = imports;
                data.glob_imports = glob_imports;
                data.reexports = reexports;
                data.glob_reexports = glob_reexports;
            }
        }
    }

    fn canonicalize_use_path(
        &self,
        mod_key: &ModuleKey,
        child_modules: &BTreeSet<String>,
        imports: &BTreeMap<String, Vec<String>>,
        leading_colon: bool,
        segments: &[String],
        allow_fallback: bool,
    ) -> Option<Vec<String>> {
        let first = segments.first()?.as_str();
        if first == "crate" {
            let mut out = Vec::with_capacity(segments.len());
            out.push(mod_key.crate_name.clone());
            out.extend_from_slice(&segments[1..]);
            return Some(out);
        }
        if first == "self" {
            let mut out = Vec::with_capacity(1 + mod_key.module_path.len() + segments.len());
            out.push(mod_key.crate_name.clone());
            out.extend(mod_key.module_path.iter().cloned());
            out.extend_from_slice(&segments[1..]);
            return Some(out);
        }
        if first == "super" {
            let super_count = segments
                .iter()
                .take_while(|s| s.as_str() == "super")
                .count();
            let keep = mod_key.module_path.len().saturating_sub(super_count);
            let mut out = Vec::new();
            out.push(mod_key.crate_name.clone());
            out.extend(mod_key.module_path[..keep].iter().cloned());
            out.extend_from_slice(&segments[super_count..]);
            return Some(out);
        }
        if leading_colon {
            return Some(segments.to_vec());
        }
        if child_modules.contains(first) {
            let mut out = Vec::new();
            out.push(mod_key.crate_name.clone());
            out.extend(mod_key.module_path.iter().cloned());
            out.extend_from_slice(segments);
            return Some(out);
        }
        if self.known_crates.contains(first) {
            return Some(segments.to_vec());
        }
        if let Some(target) = imports.get(first) {
            let mut out = target.clone();
            out.extend_from_slice(&segments[1..]);
            return Some(out);
        }
        if allow_fallback {
            Some(segments.to_vec())
        } else {
            None
        }
    }

    fn apply_manual_diagnostic_impls(&mut self) {
        let impls = self.manual_impls.clone();
        for manual in impls {
            let raw_ref = RawTypeRef {
                module: manual.module.clone(),
                leading_colon: manual.target_leading_colon,
                segments: manual.target_segments.clone(),
            };
            let resolved_key = match self.resolve_type_ref(&raw_ref) {
                Some(ResolvedTarget::WorkspaceType(key)) => key,
                _ => {
                    let Some(type_name) = manual.target_segments.last() else {
                        continue;
                    };
                    TypeKey {
                        crate_name: manual.module.crate_name.clone(),
                        module_path: manual.module.module_path.clone(),
                        type_name: type_name.clone(),
                    }
                }
            };
            let meta = self.all_type_defs.get(&resolved_key).cloned();
            let info = DiagnosticTypeInfo {
                key: resolved_key,
                file: meta.as_ref().map_or(manual.file, |m| m.file.clone()),
                is_pub: meta.as_ref().is_some_and(|m| m.is_pub),
                is_enum: meta.as_ref().is_some_and(|m| m.is_enum),
                data_kind: DiagnosticDataKind::Own,
            };
            self.record_diagnostic_type(info);
        }
    }

    fn propagate_diagnostic_forwarding(&mut self) {
        let resolved_edges: Vec<(TypeKey, TypeKey)> = self
            .forwarding_edges
            .iter()
            .filter_map(|edge| match self.resolve_type_ref(&edge.target) {
                Some(ResolvedTarget::WorkspaceType(target_key)) => {
                    Some((edge.source.clone(), target_key))
                }
                _ => None,
            })
            .collect();

        loop {
            let mut changed = false;
            for (source, target) in &resolved_edges {
                let target_has_data = self
                    .diagnostic_types
                    .get(target)
                    .is_some_and(|info| info.data_kind != DiagnosticDataKind::None);
                if !target_has_data {
                    continue;
                }
                if let Some(source_info) = self.diagnostic_types.get_mut(source)
                    && source_info.data_kind == DiagnosticDataKind::None
                {
                    source_info.data_kind = DiagnosticDataKind::Forwarded;
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
    }

    fn resolve_type_ref(&self, type_ref: &RawTypeRef) -> Option<ResolvedTarget> {
        let mut visited = HashSet::new();
        self.resolve_type_ref_inner(type_ref, 0, &mut visited)
    }

    fn resolve_type_ref_inner(
        &self,
        type_ref: &RawTypeRef,
        depth: usize,
        visited: &mut HashSet<Vec<String>>,
    ) -> Option<ResolvedTarget> {
        if depth >= MAX_RESOLVE_DEPTH {
            return None;
        }
        let segments = &type_ref.segments;
        let first = segments.first()?.as_str();
        let origin_crate = &type_ref.module.crate_name;

        let initial_candidates: Vec<Vec<String>> = if first == "crate" {
            let mut out = vec![origin_crate.clone()];
            out.extend_from_slice(&segments[1..]);
            vec![out]
        } else if first == "self" {
            let mut out = vec![origin_crate.clone()];
            out.extend(type_ref.module.module_path.iter().cloned());
            out.extend_from_slice(&segments[1..]);
            vec![out]
        } else if first == "super" {
            let super_count = segments
                .iter()
                .take_while(|s| s.as_str() == "super")
                .count();
            let keep = type_ref
                .module
                .module_path
                .len()
                .saturating_sub(super_count);
            let mut out = vec![origin_crate.clone()];
            out.extend(type_ref.module.module_path[..keep].iter().cloned());
            out.extend_from_slice(&segments[super_count..]);
            vec![out]
        } else if type_ref.leading_colon {
            vec![segments.clone()]
        } else {
            let mod_data = self.modules.get(&type_ref.module);
            if segments.len() == 1 && mod_data.is_some_and(|m| m.local_types.contains(first)) {
                let mut out = vec![origin_crate.clone()];
                out.extend(type_ref.module.module_path.iter().cloned());
                out.push(first.to_string());
                vec![out]
            } else if let Some(target) = mod_data.and_then(|m| m.imports.get(first)) {
                let mut out = target.clone();
                out.extend_from_slice(&segments[1..]);
                vec![out]
            } else if mod_data.is_some_and(|m| m.child_modules.contains(first)) {
                let mut out = vec![origin_crate.clone()];
                out.extend(type_ref.module.module_path.iter().cloned());
                out.extend_from_slice(segments);
                vec![out]
            } else if self.known_crates.contains(first) {
                vec![segments.clone()]
            } else {
                let mut candidates = Vec::new();
                if let Some(m) = mod_data {
                    for glob_prefix in &m.glob_imports {
                        let mut out = glob_prefix.clone();
                        out.extend_from_slice(segments);
                        candidates.push(out);
                    }
                }
                candidates.push(segments.clone());
                candidates
            }
        };

        let mut fallback = None;
        for candidate in initial_candidates {
            if let Some(resolved) = self.follow_path(origin_crate, candidate, depth, visited) {
                match resolved {
                    ResolvedTarget::WorkspaceType(_) | ResolvedTarget::StdIoError => {
                        return Some(resolved);
                    }
                    ResolvedTarget::External(_) => {
                        if fallback.is_none() {
                            fallback = Some(resolved);
                        }
                    }
                }
            }
        }
        fallback
    }

    fn follow_path(
        &self,
        origin_crate: &str,
        candidate: Vec<String>,
        depth: usize,
        visited: &mut HashSet<Vec<String>>,
    ) -> Option<ResolvedTarget> {
        if depth >= MAX_RESOLVE_DEPTH || candidate.len() < 2 || !visited.insert(candidate.clone()) {
            return None;
        }

        if is_std_io_error_path(&candidate) {
            return Some(ResolvedTarget::StdIoError);
        }

        let candidate_crate = &candidate[0];
        let last_idx = candidate.len() - 1;
        let direct_key = TypeKey {
            crate_name: candidate_crate.clone(),
            module_path: candidate[1..last_idx].to_vec(),
            type_name: candidate[last_idx].clone(),
        };

        let direct_mod = ModuleKey {
            crate_name: direct_key.crate_name.clone(),
            module_path: direct_key.module_path.clone(),
        };
        if let Some(alias) = self
            .modules
            .get(&direct_mod)
            .and_then(|m| m.type_aliases.get(&direct_key.type_name))
        {
            let alias_ref = RawTypeRef {
                module: direct_mod.clone(),
                leading_colon: alias.leading_colon,
                segments: alias.segments.clone(),
            };
            if let Some(resolved) = self.resolve_type_ref_inner(&alias_ref, depth + 1, visited) {
                return Some(resolved);
            }
        }

        if self.diagnostic_types.contains_key(&direct_key)
            || self.all_type_defs.contains_key(&direct_key)
        {
            return Some(ResolvedTarget::WorkspaceType(direct_key));
        }

        // Prefix splits resolve re-exported intermediate modules (e.g. `pub use
        // inner::sub;`) as well as leaf types.
        for split in 1..candidate.len() {
            let prefix_mod = ModuleKey {
                crate_name: candidate_crate.clone(),
                module_path: candidate[1..split].to_vec(),
            };
            let Some(mod_data) = self.modules.get(&prefix_mod) else {
                continue;
            };
            let name = &candidate[split];
            let rest = &candidate[split + 1..];

            if let Some(reexport) = mod_data.reexports.get(name)
                && is_export_visible(reexport.vis, origin_crate, candidate_crate)
            {
                let mut next = reexport.target.clone();
                next.extend_from_slice(rest);
                if let Some(resolved) = self.follow_path(origin_crate, next, depth + 1, visited) {
                    return Some(resolved);
                }
            }

            for (glob_target, vis) in &mod_data.glob_reexports {
                if !is_export_visible(*vis, origin_crate, candidate_crate) {
                    continue;
                }
                let mut next = glob_target.clone();
                next.push(name.clone());
                next.extend_from_slice(rest);
                if let Some(resolved) = self.follow_path(origin_crate, next, depth + 1, visited) {
                    match resolved {
                        ResolvedTarget::WorkspaceType(_) | ResolvedTarget::StdIoError => {
                            return Some(resolved);
                        }
                        ResolvedTarget::External(_) => {}
                    }
                }
            }
        }

        Some(ResolvedTarget::External(candidate))
    }

    fn resolve_diagnostic(&self, type_ref: Option<&RawTypeRef>) -> Option<DiagnosticTypeInfo> {
        let type_ref = type_ref?;
        match self.resolve_type_ref(type_ref)? {
            ResolvedTarget::WorkspaceType(key) => self.diagnostic_types.get(&key).cloned(),
            ResolvedTarget::StdIoError | ResolvedTarget::External(_) => None,
        }
    }

    fn build_report(&self, files_scanned: usize) -> DiagnosticReport {
        let mut diagnostic_types: Vec<DiagnosticTypeInfo> =
            self.diagnostic_types.values().cloned().collect();
        diagnostic_types.sort_by(|a, b| a.file.cmp(&b.file).then_with(|| a.key.cmp(&b.key)));

        let mut missing_diagnostic_forwarding: Vec<MissingDiagnosticForwarding> = self
            .pending_missing_forwarding
            .iter()
            .map(|pending| MissingDiagnosticForwarding {
                file: pending.file.clone(),
                enum_key: pending.enum_key.clone(),
                variant: pending.variant.clone(),
                wrapped_type: pending.wrapped_type.clone(),
                resolved_diagnostic: self.resolve_diagnostic(pending.wrapped_ref.as_ref()),
            })
            .collect();
        missing_diagnostic_forwarding.sort_by(|a, b| {
            a.file
                .cmp(&b.file)
                .then_with(|| a.enum_key.cmp(&b.enum_key))
                .then_with(|| a.variant.cmp(&b.variant))
        });

        let mut nontransparent_wrappers: Vec<NontransparentWrapper> = self
            .pending_nontransparent_wrappers
            .iter()
            .map(|pending| NontransparentWrapper {
                file: pending.file.clone(),
                enum_key: pending.enum_key.clone(),
                variant: pending.variant.clone(),
                wrapped_type: pending.wrapped_type.clone(),
                has_diagnostic_transparent: pending.has_diagnostic_transparent,
                resolved_diagnostic: self.resolve_diagnostic(pending.wrapped_ref.as_ref()),
            })
            .collect();
        nontransparent_wrappers.sort_by(|a, b| {
            a.file
                .cmp(&b.file)
                .then_with(|| a.enum_key.cmp(&b.enum_key))
                .then_with(|| a.variant.cmp(&b.variant))
        });

        let mut bare_io_from_variants: Vec<BareIoErrorFrom> = self
            .pending_pub_error_from_fields
            .iter()
            .filter(|pending| {
                matches!(
                    self.resolve_type_ref(&pending.wrapped_ref),
                    Some(ResolvedTarget::StdIoError)
                )
            })
            .map(|pending| BareIoErrorFrom {
                file: pending.file.clone(),
                enum_key: pending.enum_key.clone(),
                variant: pending.variant.clone(),
            })
            .collect();
        bare_io_from_variants.sort_by(|a, b| {
            a.file
                .cmp(&b.file)
                .then_with(|| a.enum_key.cmp(&b.enum_key))
                .then_with(|| a.variant.cmp(&b.variant))
        });
        bare_io_from_variants.dedup();

        DiagnosticReport {
            files_scanned,
            pub_error_diagnostic_enums: self.pub_error_diagnostic_enums,
            diagnostic_types,
            transparent_variants_total: self.transparent_variants_total,
            transparent_without_diagnostic_transparent: self
                .transparent_without_diagnostic_transparent,
            missing_diagnostic_forwarding,
            nontransparent_wrappers,
            bare_io_from_variants,
        }
    }
}

fn apply_resolved_use(
    canonical: Vec<String>,
    binding: RawUseBinding,
    export_vis: Option<ExportVis>,
    imports: &mut BTreeMap<String, Vec<String>>,
    glob_imports: &mut Vec<Vec<String>>,
    reexports: &mut BTreeMap<String, ReexportEntry>,
    glob_reexports: &mut Vec<(Vec<String>, ExportVis)>,
) {
    match binding {
        RawUseBinding::Named(name) => {
            if name == "_" {
                return;
            }
            imports.insert(name.clone(), canonical.clone());
            if let Some(vis) = export_vis {
                reexports.insert(
                    name,
                    ReexportEntry {
                        target: canonical,
                        vis,
                    },
                );
            }
        }
        RawUseBinding::Glob => {
            glob_imports.push(canonical.clone());
            if let Some(vis) = export_vis {
                glob_reexports.push((canonical, vis));
            }
        }
    }
}

fn export_visibility(vis: &Visibility) -> Option<ExportVis> {
    match vis {
        Visibility::Public(_) => Some(ExportVis::Public),
        Visibility::Restricted(_) => Some(ExportVis::Restricted),
        Visibility::Inherited => None,
    }
}

fn is_export_visible(vis: ExportVis, origin_crate: &str, target_crate: &str) -> bool {
    match vis {
        ExportVis::Public => true,
        ExportVis::Restricted => origin_crate == target_crate,
    }
}

fn is_std_io_error_path(segments: &[String]) -> bool {
    segments.len() == 3 && segments[0] == "std" && segments[1] == "io" && segments[2] == "Error"
}

fn flatten_use_tree(
    tree: &UseTree,
    leading_colon: bool,
    prefix: &mut Vec<String>,
    export_vis: Option<ExportVis>,
    out: &mut Vec<RawUseEntry>,
) {
    match tree {
        UseTree::Path(use_path) => {
            prefix.push(use_path.ident.to_string());
            flatten_use_tree(&use_path.tree, leading_colon, prefix, export_vis, out);
            prefix.pop();
        }
        UseTree::Name(use_name) => {
            let ident = use_name.ident.to_string();
            if ident == "self" {
                if let Some(last) = prefix.last().cloned() {
                    out.push(RawUseEntry {
                        leading_colon,
                        segments: prefix.clone(),
                        binding: RawUseBinding::Named(last),
                        export_vis,
                    });
                }
            } else {
                let mut segments = prefix.clone();
                segments.push(ident.clone());
                out.push(RawUseEntry {
                    leading_colon,
                    segments,
                    binding: RawUseBinding::Named(ident),
                    export_vis,
                });
            }
        }
        UseTree::Rename(use_rename) => {
            let ident = use_rename.ident.to_string();
            let rename = use_rename.rename.to_string();
            if ident == "self" {
                if !prefix.is_empty() {
                    out.push(RawUseEntry {
                        leading_colon,
                        segments: prefix.clone(),
                        binding: RawUseBinding::Named(rename),
                        export_vis,
                    });
                }
            } else {
                let mut segments = prefix.clone();
                segments.push(ident);
                out.push(RawUseEntry {
                    leading_colon,
                    segments,
                    binding: RawUseBinding::Named(rename),
                    export_vis,
                });
            }
        }
        UseTree::Glob(_) => {
            if !prefix.is_empty() {
                out.push(RawUseEntry {
                    leading_colon,
                    segments: prefix.clone(),
                    binding: RawUseBinding::Glob,
                    export_vis,
                });
            }
        }
        UseTree::Group(use_group) => {
            for item in &use_group.items {
                flatten_use_tree(item, leading_colon, prefix, export_vis, out);
            }
        }
    }
}

fn is_cfg_test(attrs: &[Attribute]) -> bool {
    for attr in attrs {
        if !attr.path().is_ident("cfg") {
            continue;
        }
        let Meta::List(list) = &attr.meta else {
            continue;
        };
        if let Ok(nested) = list.parse_args::<Meta>()
            && is_cfg_test_meta(&nested)
        {
            return true;
        }
    }
    false
}

fn is_cfg_test_meta(meta: &Meta) -> bool {
    match meta {
        Meta::Path(path) => path.is_ident("test"),
        Meta::List(list) => {
            let Ok(preds) = list.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
            else {
                return false;
            };
            if list.path.is_ident("all") {
                preds.iter().any(is_cfg_test_meta)
            } else if list.path.is_ident("any") {
                !preds.is_empty() && preds.iter().all(is_cfg_test_meta)
            } else {
                false
            }
        }
        Meta::NameValue(_) => false,
    }
}

fn flatten_metas(attrs: &[Attribute]) -> Vec<Meta> {
    let mut out = Vec::new();
    for attr in attrs {
        push_flattened_meta(&attr.meta, &mut out);
    }
    out
}

fn push_flattened_meta(meta: &Meta, out: &mut Vec<Meta>) {
    if let Meta::List(list) = meta
        && list.path.is_ident("cfg_attr")
    {
        let Ok(args) = list.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated) else {
            return;
        };
        let mut iter = args.into_iter();
        let Some(condition) = iter.next() else {
            return;
        };
        if is_cfg_test_meta(&condition) {
            return;
        }
        for inner in iter {
            push_flattened_meta(&inner, out);
        }
        return;
    }
    out.push(meta.clone());
}

fn has_derive_diagnostic(metas: &[Meta], bare_diagnostic_is_non_miette: bool) -> bool {
    has_derive_matching(metas, |path| {
        is_miette_diagnostic_path(path, bare_diagnostic_is_non_miette)
    })
}

fn has_derive_error(metas: &[Meta], thiserror_error_aliases: &BTreeSet<String>) -> bool {
    has_derive_matching(metas, |path| {
        is_thiserror_error_path(path, thiserror_error_aliases)
    })
}

fn has_derive_matching(metas: &[Meta], predicate: impl Fn(&syn::Path) -> bool) -> bool {
    for meta in metas {
        let Meta::List(list) = meta else {
            continue;
        };
        if !list.path.is_ident("derive") {
            continue;
        }
        let Ok(paths) = list.parse_args_with(Punctuated::<syn::Path, Token![,]>::parse_terminated)
        else {
            continue;
        };
        if paths.iter().any(&predicate) {
            return true;
        }
    }
    false
}

fn is_miette_diagnostic_path(path: &syn::Path, bare_diagnostic_is_non_miette: bool) -> bool {
    let segs: Vec<&syn::Ident> = path.segments.iter().map(|s| &s.ident).collect();
    match segs.as_slice() {
        [last] => *last == "Diagnostic" && !bare_diagnostic_is_non_miette,
        [.., prev, last] => *prev == "miette" && *last == "Diagnostic",
        [] => false,
    }
}

fn is_thiserror_error_path(path: &syn::Path, thiserror_error_aliases: &BTreeSet<String>) -> bool {
    let segs: Vec<&syn::Ident> = path.segments.iter().map(|s| &s.ident).collect();
    match segs.as_slice() {
        [last] => *last == "Error" || thiserror_error_aliases.contains(&last.to_string()),
        [.., prev, last] => *prev == "thiserror" && *last == "Error",
        [] => false,
    }
}

fn has_error_transparent(metas: &[Meta]) -> bool {
    for meta in metas {
        let Meta::List(list) = meta else {
            continue;
        };
        if !list.path.is_ident("error") {
            continue;
        }
        if let Ok(inner) = list.parse_args::<syn::Ident>()
            && inner == "transparent"
        {
            return true;
        }
    }
    false
}

fn has_diagnostic_transparent(metas: &[Meta]) -> bool {
    for meta in metas {
        let Meta::List(list) = meta else {
            continue;
        };
        if !list.path.is_ident("diagnostic") {
            continue;
        }
        let Ok(args) = list.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated) else {
            continue;
        };
        if args
            .iter()
            .any(|arg| matches!(arg, Meta::Path(path) if path.is_ident("transparent")))
        {
            return true;
        }
    }
    false
}

fn has_own_diagnostic_meta(metas: &[Meta]) -> bool {
    for meta in metas {
        let Meta::List(list) = meta else {
            continue;
        };
        if !list.path.is_ident("diagnostic") {
            continue;
        }
        let Ok(args) = list.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated) else {
            continue;
        };
        for arg in args {
            let ident = arg.path().get_ident().map(ToString::to_string);
            if matches!(
                ident.as_deref(),
                Some("code" | "help" | "url" | "severity" | "forward")
            ) {
                return true;
            }
        }
    }
    false
}

fn fields_have_miette_attr(fields: &Fields) -> bool {
    for field in fields {
        if is_cfg_test(&field.attrs) {
            continue;
        }
        for meta in flatten_metas(&field.attrs) {
            let ident = meta.path().get_ident().map(ToString::to_string);
            if matches!(
                ident.as_deref(),
                Some("source_code" | "label" | "help" | "related" | "diagnostic_source")
            ) {
                return true;
            }
        }
    }
    false
}

fn has_from_attr(metas: &[Meta]) -> bool {
    metas.iter().any(|meta| meta.path().is_ident("from"))
}

fn has_source_attr(metas: &[Meta]) -> bool {
    metas.iter().any(|meta| meta.path().is_ident("source"))
}

fn select_from_or_source_field(fields: &Fields) -> Option<&Field> {
    fields.iter().find(|field| {
        if is_cfg_test(&field.attrs) {
            return false;
        }
        let metas = flatten_metas(&field.attrs);
        has_from_attr(&metas) || has_source_attr(&metas)
    })
}

fn select_wrapped_field(fields: &Fields) -> Option<&Field> {
    if let Some(field) = select_from_or_source_field(fields) {
        return Some(field);
    }
    fields.iter().find(|field| !is_cfg_test(&field.attrs))
}

fn extract_variant_wrapped_type(
    variant: &Variant,
    mod_key: &ModuleKey,
) -> (String, Option<RawTypeRef>) {
    let Some(field) = select_wrapped_field(&variant.fields) else {
        return ("()".to_string(), None);
    };
    let wrapped_type = format_type(&field.ty);
    let wrapped_ref =
        extract_unwrapped_type_path(&field.ty).map(|(leading_colon, segments)| RawTypeRef {
            module: mod_key.clone(),
            leading_colon,
            segments,
        });
    (wrapped_type, wrapped_ref)
}

fn unwrap_wrapper_type(mut ty: &Type) -> &Type {
    loop {
        match ty {
            Type::Group(group) => ty = &group.elem,
            Type::Paren(paren) => ty = &paren.elem,
            Type::Path(type_path) if type_path.qself.is_none() => {
                if let Some(inner) = unwrap_box_or_arc_inner(&type_path.path) {
                    ty = inner;
                } else {
                    break;
                }
            }
            _ => break,
        }
    }
    ty
}

fn unwrap_box_or_arc_inner(path: &syn::Path) -> Option<&Type> {
    let segs: Vec<&syn::Ident> = path.segments.iter().map(|s| &s.ident).collect();
    let is_box_or_arc = match segs.as_slice() {
        [name] => *name == "Box" || *name == "Arc",
        [root, mid, name] => {
            (*root == "std" || *root == "alloc")
                && ((*mid == "boxed" && *name == "Box") || (*mid == "sync" && *name == "Arc"))
        }
        _ => false,
    };
    if !is_box_or_arc {
        return None;
    }
    let last = path.segments.last()?;
    let PathArguments::AngleBracketed(args) = &last.arguments else {
        return None;
    };
    args.args.iter().find_map(|arg| match arg {
        GenericArgument::Type(inner) => Some(inner),
        _ => None,
    })
}

fn extract_unwrapped_type_path(ty: &Type) -> Option<(bool, Vec<String>)> {
    let unwrapped = unwrap_wrapper_type(ty);
    let Type::Path(type_path) = unwrapped else {
        return None;
    };
    if type_path.qself.is_some() {
        return None;
    }
    let segments: Vec<String> = type_path
        .path
        .segments
        .iter()
        .map(|seg| seg.ident.to_string())
        .collect();
    if segments.is_empty() {
        None
    } else {
        Some((type_path.path.leading_colon.is_some(), segments))
    }
}

fn format_type(ty: &Type) -> String {
    match ty {
        Type::Group(group) => format_type(&group.elem),
        Type::Paren(paren) => format!("({})", format_type(&paren.elem)),
        Type::Path(type_path) => format_syn_path(&type_path.path),
        Type::Reference(type_ref) => {
            let mutability = if type_ref.mutability.is_some() {
                "mut "
            } else {
                ""
            };
            format!("&{mutability}{}", format_type(&type_ref.elem))
        }
        Type::TraitObject(trait_obj) => {
            let bounds: Vec<String> = trait_obj
                .bounds
                .iter()
                .filter_map(|bound| match bound {
                    syn::TypeParamBound::Trait(trait_bound) => {
                        Some(format_syn_path(&trait_bound.path))
                    }
                    syn::TypeParamBound::Lifetime(lt) => Some(format!("'{}", lt.ident)),
                    _ => None,
                })
                .collect();
            format!("dyn {}", bounds.join(" + "))
        }
        Type::Tuple(tuple) => {
            let elems: Vec<String> = tuple.elems.iter().map(format_type).collect();
            format!("({})", elems.join(", "))
        }
        _ => "<type>".to_string(),
    }
}

fn format_syn_path(path: &syn::Path) -> String {
    let mut out = String::new();
    if path.leading_colon.is_some() {
        out.push_str("::");
    }
    for (idx, seg) in path.segments.iter().enumerate() {
        if idx > 0 {
            out.push_str("::");
        }
        out.push_str(&seg.ident.to_string());
        if let PathArguments::AngleBracketed(args) = &seg.arguments {
            let formatted_args: Vec<String> = args
                .args
                .iter()
                .filter_map(|arg| match arg {
                    GenericArgument::Type(inner) => Some(format_type(inner)),
                    GenericArgument::Lifetime(lt) => Some(format!("'{}", lt.ident)),
                    _ => None,
                })
                .collect();
            if !formatted_args.is_empty() {
                out.push('<');
                out.push_str(&formatted_args.join(", "));
                out.push('>');
            }
        }
    }
    out
}
