//! Whether a runner's configuration loads the plugin that applies a
//! selection of `turbo trace`.
//!
//! The plugins of `@turbo/trace` (`withTurboTrace` of `@turbo/trace/jest`,
//! `turboTrace` of `@turbo/trace/vitest`) drop the test files that the
//! document named by `TURBO_TRACE_SELECTION` lists as not selected. A caller
//! that hands a task such a document asks here first whether the task's
//! runner would read it.
//!
//! A configuration loads the plugin when the configuration file, a local
//! module it loads, or a first-party workspace package it loads names the
//! plugin's module as a string (`require("@turbo/trace/jest")`, `import ...
//! from "@turbo/trace/vitest"`). That is evidence, not proof: a module that
//! names the plugin and does not apply it counts. The answer never decides
//! which tests run. With the plugin absent after a `true`, the runner ignores
//! the document and runs every test; after a `false`, no document is handed
//! over.

use std::path::{Path, PathBuf};

use crate::{
    fsx, jest,
    jsconfig::{self, LoadOptions},
    vitest,
};

/// How many levels of helper modules are searched for the plugin: a
/// package's configuration, the repository's shared one, and what that one
/// is assembled from.
const HELPER_DEPTH: u32 = 3;

/// The module of the plugin for `framework` (`jest`, `vitest`), if it has
/// one.
pub fn module_of(framework: &str) -> Option<&'static str> {
    match framework {
        "jest" => Some("@turbo/trace/jest"),
        "vitest" => Some("@turbo/trace/vitest"),
        _ => None,
    }
}

/// The configuration that a run of `framework` started in `dir` reads when
/// its command names none: jest's configuration file or the `jest` key of
/// `package.json`, vitest's `vitest.config.*` before `vite.config.*`.
pub fn config_in_dir(framework: &str, dir: &Path) -> Option<PathBuf> {
    match framework {
        "jest" => jest::config_in_dir(dir),
        "vitest" => fsx::first_existing(dir, vitest::CONFIG_NAMES),
        _ => None,
    }
}

/// Whether the configuration file `config` of `framework` loads the plugin
/// (see the module docs).
pub fn loaded_by(framework: &str, config: &Path) -> bool {
    let Some(module) = module_of(framework) else {
        return false;
    };
    let loaded = jsconfig::load(
        config,
        LoadOptions {
            helper_depth: HELPER_DEPTH,
            follow_factories: true,
            ..LoadOptions::default()
        },
    );
    loaded
        .files
        .iter()
        // A JSON file loads no module.
        .filter(|file| file.extension().is_none_or(|e| e != "json"))
        .any(|file| fsx::read(file).is_ok_and(|src| names_module(&src, module)))
}

/// Whether `src` holds `module` as a whole string literal.
fn names_module(src: &[u8], module: &str) -> bool {
    let needle = module.as_bytes();
    let mut from = 0;
    while let Some(at) = find(&src[from..], needle).map(|i| from + i) {
        let before = at.checked_sub(1).map(|i| src[i]);
        let after = src.get(at + needle.len()).copied();
        if matches!(before, Some(b'"' | b'\'' | b'`')) && before == after {
            return true;
        }
        from = at + needle.len();
    }
    false
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    fn write(dir: &Path, name: &str, text: &str) -> PathBuf {
        let path = dir.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, text).unwrap();
        path
    }

    #[test]
    fn the_module_as_a_string_literal() {
        let module = "@turbo/trace/jest";
        for yes in [
            "const { withTurboTrace } = require(\"@turbo/trace/jest\");",
            "import { withTurboTrace } from '@turbo/trace/jest';",
            "const m = await import(`@turbo/trace/jest`);",
        ] {
            assert!(names_module(yes.as_bytes(), module), "{yes}");
        }
        for no in [
            "require(\"@turbo/trace/jest/filter\")",
            "require(\"not-@turbo/trace/jest\")",
            "require(\"@turbo/trace/vitest\")",
            "require('@turbo/trace/jest\")",
            "@turbo/trace/jest",
            "",
        ] {
            assert!(!names_module(no.as_bytes(), module), "{no}");
        }
    }

    #[test]
    fn a_jest_configuration_that_wraps_itself() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let with = write(
            root,
            "with/jest.config.js",
            "const { withTurboTrace } = require(\"@turbo/trace/jest\");\nmodule.exports = \
             withTurboTrace({ testEnvironment: \"node\" });\n",
        );
        let without = write(
            root,
            "without/jest.config.js",
            "module.exports = { testEnvironment: \"node\" };\n",
        );
        assert_eq!(
            config_in_dir("jest", &root.join("with")),
            Some(with.clone())
        );
        assert!(loaded_by("jest", &with));
        assert!(!loaded_by("jest", &without));
        // The plugin of another runner is not this runner's.
        assert!(!loaded_by("vitest", &with));
        assert!(!loaded_by("mocha", &with));
        assert_eq!(config_in_dir("mocha", &root.join("with")), None);
    }

    #[test]
    fn a_vitest_configuration_with_the_plugin() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let with = write(
            root,
            "with/vitest.config.ts",
            "import { turboTrace } from \"@turbo/trace/vitest\";\nimport { defineConfig } from \
             \"vitest/config\";\n\nexport default defineConfig({ plugins: [turboTrace()] });\n",
        );
        // vitest reads `vitest.config.*` before `vite.config.*`.
        write(
            root,
            "with/vite.config.ts",
            "export default { plugins: [] };\n",
        );
        let without = write(
            root,
            "without/vite.config.ts",
            "import { defineConfig } from \"vitest/config\";\n\nexport default defineConfig({});\n",
        );
        assert_eq!(
            config_in_dir("vitest", &root.join("with")),
            Some(with.clone())
        );
        assert_eq!(
            config_in_dir("vitest", &root.join("without")),
            Some(without.clone())
        );
        assert_eq!(config_in_dir("vitest", root), None);
        assert!(loaded_by("vitest", &with));
        assert!(!loaded_by("vitest", &without));
    }

    #[test]
    fn a_configuration_that_takes_the_plugin_from_a_shared_module() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(
            root,
            "jest.base.js",
            "const { withTurboTrace } = require(\"@turbo/trace/jest\");\nmodule.exports = \
             (config) => withTurboTrace({ testEnvironment: \"node\", ...config });\n",
        );
        let config = write(
            root,
            "packages/web/jest.config.js",
            "const base = require(\"../../jest.base.js\");\nmodule.exports = base({ rootDir: \
             __dirname });\n",
        );
        assert!(loaded_by("jest", &config));
    }
}
