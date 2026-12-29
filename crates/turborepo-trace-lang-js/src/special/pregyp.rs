use serde_json::Value;

use super::Platform;

pub(crate) const MAX_PATTERN_BYTES: usize = 4096;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ModulePattern {
    pub pattern: String,
    pub unknown: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NoPattern {
    Missing,
    TooLarge,
}

pub(crate) fn module_pattern(pj: &Value, platform: &Platform) -> Result<ModulePattern, NoPattern> {
    let binary = pj.get("binary").ok_or(NoPattern::Missing)?;
    let module_name = binary
        .get("module_name")
        .and_then(Value::as_str)
        .ok_or(NoPattern::Missing)?;
    let module_path = binary
        .get("module_path")
        .and_then(Value::as_str)
        .ok_or(NoPattern::Missing)?;
    let version = pj.get("version").and_then(Value::as_str).unwrap_or("");
    let (core, build) = version.split_once('+').unwrap_or((version, ""));
    let (core, prerelease) = core.split_once('-').unwrap_or((core, ""));
    let mut nums = core.split('.');
    let (major, minor, patch) = (
        nums.next().unwrap_or(""),
        nums.next().unwrap_or(""),
        nums.next().unwrap_or(""),
    );
    let napi: Vec<String> = binary
        .get("napi_versions")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_u64().map(|n| n.to_string()))
                .collect()
        })
        .unwrap_or_default();
    let napi_build = (napi.len() == 1).then(|| napi[0].clone());
    let name = pj.get("name").and_then(Value::as_str).unwrap_or("");

    let lookup = |key: &str| -> Option<String> {
        Some(match key {
            "name" => name.to_string(),
            "module_name" => module_name.to_string(),
            "version" => version.to_string(),
            "major" => major.to_string(),
            "minor" => minor.to_string(),
            "patch" => patch.to_string(),
            "prerelease" => prerelease.to_string(),
            "build" => build.to_string(),
            "configuration" => "Release".to_string(),
            "platform" | "target_platform" => platform.node_os().to_string(),
            "arch" | "target_arch" => platform.node_arch().to_string(),
            "libc" => platform.libc.as_str().to_string(),
            "runtime" => "node".to_string(),
            "napi_build_version" | "napi_version" => napi_build.clone()?,
            "node_napi_label" => format!("napi-v{}", napi_build.clone()?),
            "node_abi_napi" if napi_build.is_some() => "napi".to_string(),
            _ => return None,
        })
    };

    let mut unknown = Vec::new();
    let mut expand = |tpl: &str| -> Option<String> {
        let mut out = String::new();
        let mut rest = tpl;
        while let Some(open) = rest.find('{') {
            let Some(close) = rest[open..].find('}') else {
                break;
            };
            push_bounded(&mut out, &rest[..open])?;
            let key = &rest[open + 1..open + close];
            match lookup(key) {
                Some(v) => push_bounded(&mut out, &v)?,
                None => {
                    if !unknown.iter().any(|u| u == key) {
                        unknown.push(key.to_string());
                    }
                    push_bounded(&mut out, "*")?;
                }
            }
            rest = &rest[open + close + 1..];
        }
        push_bounded(&mut out, rest)?;
        Some(out)
    };
    let dir = expand(module_path).ok_or(NoPattern::TooLarge)?;
    let file = expand(module_name).ok_or(NoPattern::TooLarge)?;
    let dir = dir.trim_start_matches("./").trim_end_matches('/');
    let pattern = if dir.is_empty() || dir == "." {
        format!("{file}.node")
    } else {
        format!("{dir}/{file}.node")
    };
    Ok(ModulePattern { pattern, unknown })
}

fn push_bounded(out: &mut String, s: &str) -> Option<()> {
    if out.len().checked_add(s.len())? > MAX_PATTERN_BYTES {
        return None;
    }
    out.push_str(s);
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lx() -> Platform {
        Platform::parse("linux/x64").unwrap()
    }

    #[test]
    fn napi_template() {
        let pj = serde_json::json!({
            "name": "bcrypt", "version": "5.1.1",
            "binary": {
                "module_name": "bcrypt_lib",
                "module_path": "./lib/binding/napi-v{napi_build_version}",
                "napi_versions": [3]
            }
        });
        let m = module_pattern(&pj, &lx()).unwrap();
        assert_eq!(m.pattern, "lib/binding/napi-v3/bcrypt_lib.node");
        assert!(m.unknown.is_empty());
    }

    #[test]
    fn abi_template_is_partial() {
        let pj = serde_json::json!({
            "name": "sqlite3", "version": "5.0.0",
            "binary": {
                "module_name": "node_sqlite3",
                "module_path": "./lib/binding/{configuration}/{node_abi}-{platform}-{libc}-{arch}/"
            }
        });
        let m = module_pattern(&pj, &lx()).unwrap();
        assert_eq!(
            m.pattern,
            "lib/binding/Release/*-linux-glibc-x64/node_sqlite3.node"
        );
        assert_eq!(m.unknown, ["node_abi"]);
        assert_eq!(
            module_pattern(&serde_json::json!({"name": "x"}), &lx()),
            Err(NoPattern::Missing)
        );
    }

    #[test]
    fn repeated_placeholder_does_not_expand_past_the_budget() {
        let pj = serde_json::json!({
            "name": "x".repeat(MAX_PATTERN_BYTES),
            "binary": {
                "module_name": "addon",
                "module_path": "{name}".repeat(MAX_PATTERN_BYTES),
            }
        });
        let out = module_pattern(&pj, &lx());
        assert!(matches!(out, Err(NoPattern::TooLarge)));
    }

    #[test]
    fn long_but_plausible_template_expands() {
        let pj = serde_json::json!({
            "name": "@scope/a-package-with-a-long-name", "version": "1.2.3",
            "binary": {
                "module_name": "native_addon",
                "module_path": "./lib/binding/{configuration}/{platform}-{arch}/{major}.{minor}.{patch}"
            }
        });
        let m = module_pattern(&pj, &lx()).unwrap();
        assert_eq!(
            m.pattern,
            "lib/binding/Release/linux-x64/1.2.3/native_addon.node"
        );
    }
}
