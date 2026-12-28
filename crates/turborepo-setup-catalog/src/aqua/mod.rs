//! The aqua package model that the catalog needs, read with serde_yaml_ng and
//! evaluated with the compact template and constraint implementations here.

use std::collections::{BTreeMap, HashMap};
use std::fmt;

use serde::de::{self, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};

mod expr;
mod template;
mod version;

pub(crate) use expr::version_constraint_ok;

#[derive(Debug, Default, Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum AquaPackageType {
    GithubArchive,
    GithubContent,
    #[default]
    GithubRelease,
    Http,
    GoInstall,
    GoBuild,
    Cargo,
}

impl fmt::Display for AquaPackageType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            AquaPackageType::GithubArchive => "github_archive",
            AquaPackageType::GithubContent => "github_content",
            AquaPackageType::GithubRelease => "github_release",
            AquaPackageType::Http => "http",
            AquaPackageType::GoInstall => "go_install",
            AquaPackageType::GoBuild => "go_build",
            AquaPackageType::Cargo => "cargo",
        })
    }
}

#[derive(Debug, Default, Deserialize, Clone)]
#[serde(default)]
pub(crate) struct AquaPackage {
    pub r#type: Option<AquaPackageType>,
    pub repo_owner: String,
    pub repo_name: String,
    pub name: Option<String>,
    pub asset: String,
    pub url: String,
    pub format: String,
    pub rosetta2: Option<bool>,
    pub windows_arm_emulation: Option<bool>,
    pub complete_windows_ext: Option<bool>,
    pub windows_ext: String,
    pub append_ext: Option<bool>,
    pub supported_envs: Vec<String>,
    pub files: Vec<AquaFile>,
    pub vars: Vec<AquaVar>,
    #[serde(default, deserialize_with = "deserialize_string_map")]
    pub replacements: BTreeMap<String, String>,
    pub version_prefix: Option<String>,
    pub version_constraint: String,
    pub version_overrides: Vec<AquaPackage>,
    pub no_asset: Option<bool>,
    pub private: bool,
    pub error_message: Option<String>,
    pub path: Option<String>,
    #[serde(default, deserialize_with = "deserialize_registry_aliases")]
    pub aliases: Vec<String>,
    format_overrides: Vec<AquaFormatOverride>,
    overrides: Vec<AquaOverride>,
}

#[derive(Debug, Default, Deserialize, Clone)]
#[serde(default)]
pub(crate) struct AquaFile {
    pub name: String,
    pub src: Option<String>,
}

#[derive(Debug, Default, Deserialize, Clone)]
pub(crate) struct AquaVar {
    pub name: String,
    #[serde(default, deserialize_with = "deserialize_optional_scalar_string")]
    pub default: Option<String>,
    #[serde(default)]
    pub required: bool,
}

#[derive(Debug, Deserialize, Clone)]
struct AquaOverride {
    #[serde(flatten)]
    pkg: AquaPackage,
    goos: Option<String>,
    goarch: Option<String>,
    #[serde(default)]
    envs: Vec<String>,
    #[serde(default)]
    variants: Vec<AquaVariant>,
}

#[derive(Debug, Deserialize, Clone)]
struct AquaFormatOverride {
    goos: String,
    format: String,
}

#[derive(Debug, Deserialize, Clone)]
struct AquaVariant {
    key: String,
    value: String,
}

#[derive(Debug, Copy, Clone, Default)]
struct AquaRuntime<'a> {
    libc: Option<&'a str>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct RegistryYaml {
    pub packages: Vec<AquaPackage>,
}

impl RegistryYaml {
    pub(crate) fn from_yaml(text: &str) -> Result<Self, serde_yaml_ng::Error> {
        if text.contains("<<:") {
            let mut value: serde_yaml_ng::Value = serde_yaml_ng::from_str(text)?;
            value.apply_merge()?;
            serde_yaml_ng::from_value(value)
        } else {
            serde_yaml_ng::from_str(text)
        }
    }
}

#[derive(PartialEq, Eq, PartialOrd, Ord, Hash)]
struct ScalarString(String);

impl<'de> Deserialize<'de> for ScalarString {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ScalarVisitor;

        impl Visitor<'_> for ScalarVisitor {
            type Value = ScalarString;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a scalar string")
            }

            fn visit_str<E: de::Error>(self, v: &str) -> Result<ScalarString, E> {
                Ok(ScalarString(v.to_owned()))
            }

            fn visit_string<E: de::Error>(self, v: String) -> Result<ScalarString, E> {
                Ok(ScalarString(v))
            }

            fn visit_bool<E: de::Error>(self, v: bool) -> Result<ScalarString, E> {
                Ok(ScalarString(v.to_string()))
            }

            fn visit_i64<E: de::Error>(self, v: i64) -> Result<ScalarString, E> {
                Ok(ScalarString(v.to_string()))
            }

            fn visit_u64<E: de::Error>(self, v: u64) -> Result<ScalarString, E> {
                Ok(ScalarString(v.to_string()))
            }

            fn visit_i128<E: de::Error>(self, v: i128) -> Result<ScalarString, E> {
                Ok(ScalarString(v.to_string()))
            }

            fn visit_u128<E: de::Error>(self, v: u128) -> Result<ScalarString, E> {
                Ok(ScalarString(v.to_string()))
            }

            fn visit_f64<E: de::Error>(self, v: f64) -> Result<ScalarString, E> {
                Ok(ScalarString(format!("{v:?}")))
            }
        }

        deserializer.deserialize_any(ScalarVisitor)
    }
}

fn deserialize_optional_scalar_string<'de, D>(
    deserializer: D,
) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(Option::<ScalarString>::deserialize(deserializer)?.map(|s| s.0))
}

fn deserialize_string_map<'de, D>(
    deserializer: D,
) -> Result<BTreeMap<String, String>, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(deserialize_optional_string_map(deserializer)?.unwrap_or_default())
}

fn deserialize_optional_string_map<'de, D>(
    deserializer: D,
) -> Result<Option<BTreeMap<String, String>>, D::Error>
where
    D: Deserializer<'de>,
{
    let map = Option::<BTreeMap<ScalarString, ScalarString>>::deserialize(deserializer)?;
    Ok(map.map(|map| {
        map.into_iter()
            .map(|(k, v)| (k.0, v.0))
            .collect()
    }))
}

fn deserialize_registry_aliases<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: Deserializer<'de>,
{
    struct AliasesVisitor;

    impl<'de> Visitor<'de> for AliasesVisitor {
        type Value = Vec<String>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("aliases")
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Vec<String>, A::Error> {
            let mut aliases = Vec::new();
            while let Some(value) = seq.next_element::<serde_yaml_ng::Value>()? {
                if let serde_yaml_ng::Value::Mapping(map) = value
                    && let Some(serde_yaml_ng::Value::String(name)) =
                        map.get(serde_yaml_ng::Value::String("name".into()))
                {
                    aliases.push(name.clone());
                }
            }
            Ok(aliases)
        }

        fn visit_unit<E: de::Error>(self) -> Result<Vec<String>, E> {
            Ok(Vec::new())
        }

        fn visit_none<E: de::Error>(self) -> Result<Vec<String>, E> {
            Ok(Vec::new())
        }

        fn visit_some<D: Deserializer<'de>>(
            self,
            deserializer: D,
        ) -> Result<Vec<String>, D::Error> {
            deserializer.deserialize_any(self)
        }

        fn visit_bool<E: de::Error>(self, _: bool) -> Result<Vec<String>, E> {
            Ok(Vec::new())
        }

        fn visit_i64<E: de::Error>(self, _: i64) -> Result<Vec<String>, E> {
            Ok(Vec::new())
        }

        fn visit_u64<E: de::Error>(self, _: u64) -> Result<Vec<String>, E> {
            Ok(Vec::new())
        }

        fn visit_f64<E: de::Error>(self, _: f64) -> Result<Vec<String>, E> {
            Ok(Vec::new())
        }

        fn visit_str<E: de::Error>(self, _: &str) -> Result<Vec<String>, E> {
            Ok(Vec::new())
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Vec<String>, A::Error> {
            while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
            Ok(Vec::new())
        }
    }

    deserializer.deserialize_any(AliasesVisitor)
}

impl AquaPackage {
    pub(crate) fn package_type(&self) -> AquaPackageType {
        self.r#type.unwrap_or_default()
    }

    pub(crate) fn with_version_libc(
        mut self,
        versions: &[&str],
        os: &str,
        arch: &str,
        libc: Option<&str>,
    ) -> AquaPackage {
        let runtime = AquaRuntime { libc };
        if let Some(chosen) = self
            .version_override(versions)
            .filter(|vo| !std::ptr::eq(*vo, &self))
            .cloned()
        {
            self = apply_override(self, &chosen);
        }
        self.apply_format_override(os);
        if let Some(pkg) = self
            .overrides
            .iter()
            .find(|o| o.matches(os, arch, runtime))
            .map(|o| o.pkg.clone())
        {
            self = apply_override(self, &pkg);
        }
        self
    }

    fn apply_format_override(&mut self, os: &str) {
        if let Some(format_override) = self
            .format_overrides
            .iter()
            .find(|format_override| format_override.goos == os)
        {
            self.format = format_override.format.clone();
        }
    }

    fn version_override(&self, versions: &[&str]) -> Option<&AquaPackage> {
        if self.version_constraint.is_empty() {
            return Some(self);
        }
        std::iter::once(self)
            .chain(&self.version_overrides)
            .find(|vo| {
                versions.iter().any(|version| {
                    let version_prefix = vo
                        .version_prefix
                        .as_ref()
                        .or(self.version_prefix.as_ref());
                    if version_prefix.is_some_and(|prefix| !version.starts_with(prefix)) {
                        return false;
                    }
                    if vo.version_constraint.is_empty() {
                        true
                    } else {
                        version_constraint_ok(&vo.version_constraint, version)
                    }
                })
            })
    }

    pub(crate) fn windows_ext(&self) -> &str {
        if self.windows_ext.is_empty() {
            match self.package_type() {
                AquaPackageType::GithubArchive | AquaPackageType::GithubContent => ".sh",
                _ => ".exe",
            }
        } else {
            &self.windows_ext
        }
    }

    fn complete_windows_ext_enabled(&self) -> bool {
        match self.complete_windows_ext {
            Some(complete) => complete,
            None => !matches!(
                self.package_type(),
                AquaPackageType::GithubArchive | AquaPackageType::GithubContent
            ),
        }
    }

    fn complete_windows_ext(&self, s: &str) -> String {
        if self.complete_windows_ext_enabled() {
            append_str_ext(s, self.windows_ext())
        } else {
            s.to_owned()
        }
    }

    fn os_file_ext_is_empty(&self, s: &str, version: &str) -> bool {
        let filename = s.rsplit('/').next().unwrap_or_default();
        file_ext_is_empty(filename, version)
    }

    fn append_ext(&self, s: String) -> String {
        if self.append_ext == Some(false) || self.format.is_empty() || self.format == "raw" {
            return s;
        }
        if self.detect_format(&s) != "raw" || s.ends_with(&format!(".{}", self.format)) {
            return s;
        }
        format!("{}.{}", s, self.format)
    }

    fn detect_format(&self, asset_name: &str) -> &'static str {
        for &format in AQUA_ASSET_FORMATS {
            if asset_name.ends_with(&format!(".{format}")) {
                return format;
            }
        }
        "raw"
    }

    fn asset_without_appended_ext(
        &self,
        v: &str,
        overrides: &HashMap<String, String>,
        os: &str,
        arch: &str,
    ) -> Result<String, String> {
        if self.asset.is_empty() && self.url.split('/').count() > "//".len() {
            let asset = self.url.rsplit('/').next().unwrap_or("");
            self.parse_aqua_str(asset, v, overrides, os, arch)
        } else {
            self.parse_aqua_str(&self.asset, v, overrides, os, arch)
        }
    }

    fn finish_asset(&self, asset: String, v: &str, os: &str) -> Result<String, String> {
        let asset = self.append_ext(asset);
        self.complete_windows_ext_to_asset(&asset, v, os)
    }

    pub(crate) fn format(&self, v: &str, os: &str, arch: &str) -> Result<&str, String> {
        if self.package_type() == AquaPackageType::GithubArchive {
            return Ok("tar.gz");
        }
        if self.format.is_empty() {
            let asset = if !self.asset.is_empty() {
                self.asset_without_appended_ext(v, &HashMap::default(), os, arch)?
            } else if !self.url.is_empty() {
                self.parse_aqua_str(&self.url, v, &HashMap::default(), os, arch)?
            } else {
                String::new()
            };
            Ok(self.detect_format(&asset))
        } else {
            Ok(&self.format)
        }
    }

    pub(crate) fn asset(&self, v: &str, os: &str, arch: &str) -> Result<String, String> {
        let asset = self.asset_without_appended_ext(v, &HashMap::default(), os, arch)?;
        self.finish_asset(asset, v, os)
    }

    pub(crate) fn url(&self, v: &str, os: &str, arch: &str) -> Result<String, String> {
        let url = self.parse_aqua_str(&self.url, v, &HashMap::default(), os, arch)?;
        let url = self.append_ext(url);
        self.complete_windows_ext_to_asset(&url, v, os)
    }

    fn parse_aqua_str(
        &self,
        s: &str,
        v: &str,
        overrides: &HashMap<String, String>,
        os: &str,
        arch: &str,
    ) -> Result<String, String> {
        let mut ctx = self.template_context(&self.replacements, v, os, arch);
        ctx.extend(self.vars_ctx()?);
        ctx.extend(overrides.clone());
        template::render(s, &ctx)
    }

    fn actual_arch<'a>(&self, os: &str, arch: &'a str) -> &'a str {
        if (os == "darwin" && arch == "arm64" && self.rosetta2.unwrap_or(false))
            || (os == "windows" && arch == "arm64" && self.windows_arm_emulation.unwrap_or(false))
        {
            "amd64"
        } else {
            arch
        }
    }

    fn template_context(
        &self,
        replacements: &BTreeMap<String, String>,
        v: &str,
        os: &str,
        arch: &str,
    ) -> HashMap<String, String> {
        let actual_arch = self.actual_arch(os, arch);
        let replace = |s: &str| {
            replacements
                .get(s)
                .cloned()
                .unwrap_or_else(|| s.to_owned())
        };
        let semver = if let Some(prefix) = &self.version_prefix {
            v.strip_prefix(prefix).unwrap_or(v)
        } else {
            v
        };
        HashMap::from([
            ("Version".into(), replace(v)),
            ("SemVer".into(), replace(semver)),
            ("OS".into(), replace(os)),
            ("GOOS".into(), replace(os)),
            ("GOARCH".into(), replace(actual_arch)),
            ("Arch".into(), replace(actual_arch)),
            ("Format".into(), replace(&self.format)),
        ])
    }

    fn vars_ctx(&self) -> Result<HashMap<String, String>, String> {
        let mut ctx = HashMap::new();
        for var in &self.vars {
            if var.name.is_empty() {
                return Err("aqua var name is empty".into());
            }
            if var.required && var.default.is_none() {
                return Err(format!("required aqua var not set: {}", var.name));
            }
            if let Some(value) = &var.default {
                ctx.insert(format!("Vars.{}", var.name), value.clone());
            }
        }
        Ok(ctx)
    }

    fn complete_windows_ext_to_asset(
        &self,
        s: &str,
        v: &str,
        os: &str,
    ) -> Result<String, String> {
        if os != "windows" || s.ends_with(".exe") || s.ends_with(".jar") {
            return Ok(s.to_owned());
        }
        if self.format == "raw" {
            return Ok(self.complete_windows_ext(s));
        }
        if !self.format.is_empty() {
            return Ok(s.to_owned());
        }
        if self.os_file_ext_is_empty(s, v) {
            return Ok(self.complete_windows_ext(s));
        }
        Ok(s.to_owned())
    }

    pub(crate) fn complete_windows_ext_to_file_src(
        &self,
        src: &str,
        v: &str,
        os: &str,
    ) -> String {
        if os != "windows" || !self.complete_windows_ext_enabled() {
            return src.to_owned();
        }
        if self.os_file_ext_is_empty(src, v) {
            self.complete_windows_ext(src)
        } else {
            src.to_owned()
        }
    }
}

impl AquaFile {
    pub(crate) fn src(
        &self,
        pkg: &AquaPackage,
        v: &str,
        os: &str,
        arch: &str,
    ) -> Result<Option<String>, String> {
        let asset = pkg.asset(v, os, arch)?;
        let asset = asset_without_ext(&asset);
        let mut ctx = HashMap::new();
        ctx.insert("AssetWithoutExt".into(), asset.to_owned());
        ctx.insert("FileName".into(), self.name.clone());
        self.src
            .as_ref()
            .map(|src| pkg.parse_aqua_str(src, v, &ctx, os, arch))
            .transpose()
    }
}

impl AquaOverride {
    fn matches(&self, os: &str, arch: &str, runtime: AquaRuntime<'_>) -> bool {
        self.goos.as_ref().is_none_or(|goos| goos == os)
            && self.goarch.as_ref().is_none_or(|goarch| goarch == arch)
            && (self.envs.is_empty() || envs_match(&self.envs, os, arch))
            && self
                .variants
                .iter()
                .all(|variant| variant.matches(os, runtime))
    }
}

impl AquaVariant {
    fn matches(&self, os: &str, runtime: AquaRuntime<'_>) -> bool {
        match self.key.as_str() {
            "libc" => match (
                normalize_libc(runtime.libc),
                normalize_libc(Some(&self.value)),
            ) {
                (Some(actual), Some(expected)) => os == "linux" && actual == expected,
                _ => false,
            },
            _ => false,
        }
    }
}

fn normalize_libc(libc: Option<&str>) -> Option<&str> {
    match libc? {
        "glibc" | "gnu" => Some("gnu"),
        "musl" => Some("musl"),
        _ => None,
    }
}

fn envs_match(envs: &[String], os: &str, arch: &str) -> bool {
    let os_arch = format!("{os}/{arch}");
    envs.iter()
        .any(|env| env == "all" || env == os || env == arch || env == &os_arch)
}

fn apply_override(mut orig: AquaPackage, avo: &AquaPackage) -> AquaPackage {
    if let Some(r#type) = avo.r#type {
        orig.r#type = Some(r#type);
    }
    if !avo.repo_owner.is_empty() {
        orig.repo_owner = avo.repo_owner.clone();
    }
    if !avo.repo_name.is_empty() {
        orig.repo_name = avo.repo_name.clone();
    }
    if !avo.asset.is_empty() {
        orig.asset = avo.asset.clone();
    }
    if !avo.url.is_empty() {
        orig.url = avo.url.clone();
    }
    if !avo.format.is_empty() {
        orig.format = avo.format.clone();
    }
    if avo.rosetta2.is_some() {
        orig.rosetta2 = avo.rosetta2;
    }
    if avo.windows_arm_emulation.is_some() {
        orig.windows_arm_emulation = avo.windows_arm_emulation;
    }
    if avo.complete_windows_ext.is_some() {
        orig.complete_windows_ext = avo.complete_windows_ext;
    }
    if !avo.windows_ext.is_empty() {
        orig.windows_ext = avo.windows_ext.clone();
    }
    if avo.append_ext.is_some() {
        orig.append_ext = avo.append_ext;
    }
    if !avo.supported_envs.is_empty() {
        orig.supported_envs = avo.supported_envs.clone();
    }
    if !avo.files.is_empty() {
        orig.files = avo.files.clone();
    }
    if !avo.vars.is_empty() {
        orig.vars = avo.vars.clone();
    }
    orig.replacements.extend(avo.replacements.clone());
    if let Some(version_prefix) = avo.version_prefix.clone() {
        orig.version_prefix = Some(version_prefix);
    }
    if !avo.format_overrides.is_empty() {
        orig.format_overrides = avo.format_overrides.clone();
    }
    if !avo.overrides.is_empty() {
        orig.overrides = avo.overrides.clone();
    }
    if avo.no_asset.is_some() {
        orig.no_asset = avo.no_asset;
    }
    if let Some(error_message) = avo.error_message.clone() {
        orig.error_message = Some(error_message);
    }
    if let Some(path) = avo.path.clone() {
        orig.path = Some(path);
    }
    orig
}

const AQUA_ASSET_FORMATS: &[&str] = &[
    "tar.br", "tar.bz2", "tar.gz", "tar.lz4", "tar.sz", "tar.xz", "tbr", "tbz", "tbz2", "tgz",
    "tlz4", "tsz", "txz", "tar.zst", "zip", "7z", "gz", "bz2", "lz4", "sz", "xz", "zst", "dmg",
    "pkg", "rar", "tar",
];

fn asset_without_ext(asset: &str) -> &str {
    AQUA_ASSET_FORMATS
        .iter()
        .find_map(|format| asset.strip_suffix(format)?.strip_suffix('.'))
        .unwrap_or(asset)
}

fn append_str_ext(s: &str, ext: &str) -> String {
    if ext.is_empty() {
        return s.to_owned();
    }
    if ext.starts_with('.') {
        format!("{s}{ext}")
    } else {
        format!("{s}.{ext}")
    }
}

fn file_ext(filename: &str, version: &str) -> Option<String> {
    let version = version.trim_start_matches(['v', 'V']);
    let filename = file_name_without_version(filename, version);
    filename
        .rsplit_once('.')
        .and_then(|(_, ext)| is_likely_file_extension(ext).then(|| ext.to_owned()))
}

fn file_ext_is_empty(filename: &str, version: &str) -> bool {
    file_ext(filename, version).is_none()
}

fn file_name_without_version<'a>(file_name: &'a str, version: &str) -> std::borrow::Cow<'a, str> {
    use std::borrow::Cow;
    if version.is_empty() {
        return Cow::Borrowed(file_name);
    }
    let mut stripped = None::<String>;
    let mut anchor = 0;
    let mut search_start = 0;
    while let Some(relative_start) = file_name[search_start..].find(version) {
        let start = search_start + relative_start;
        let end = start + version.len();
        if is_version_boundary_before(file_name, start)
            && is_version_boundary_after(file_name, end)
        {
            stripped
                .get_or_insert_with(|| String::with_capacity(file_name.len()))
                .push_str(&file_name[anchor..start]);
            anchor = end;
            search_start = end;
        } else {
            search_start = start
                + file_name[start..]
                    .chars()
                    .next()
                    .map(char::len_utf8)
                    .unwrap_or(1);
        }
    }
    match stripped {
        Some(mut stripped) => {
            stripped.push_str(&file_name[anchor..]);
            Cow::Owned(stripped)
        }
        None => Cow::Borrowed(file_name),
    }
}

fn is_version_boundary_before(s: &str, index: usize) -> bool {
    let Some((prev_index, prev)) = s[..index].char_indices().next_back() else {
        return true;
    };
    match prev {
        '-' | '_' | '+' | ' ' => true,
        '.' => s[..prev_index]
            .chars()
            .next_back()
            .is_none_or(|c| !c.is_ascii_digit()),
        'v' | 'V' => s[..prev_index]
            .chars()
            .next_back()
            .is_none_or(|c| matches!(c, '-' | '_' | '+' | ' ' | '.')),
        _ => false,
    }
}

fn is_version_boundary_after(s: &str, index: usize) -> bool {
    let Some(next) = s[index..].chars().next() else {
        return true;
    };
    match next {
        '-' | '_' | '+' | ' ' => true,
        '.' => s[index + next.len_utf8()..]
            .chars()
            .next()
            .is_none_or(|c| !c.is_ascii_digit()),
        _ => false,
    }
}

fn is_likely_file_extension(ext: &str) -> bool {
    !ext.is_empty()
        && !ext.chars().all(|c| c.is_ascii_digit())
        && !ext.chars().any(|c| matches!(c, '-' | '_' | '+' | ' '))
}
