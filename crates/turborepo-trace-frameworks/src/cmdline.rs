//! Files that a `jest` or `vitest` run loads because its command says so, not
//! its configuration.
//!
//! A `package.json` script can add to what the runner loads for every test:
//!
//! | In the script | Loaded |
//! |---|---|
//! | `jest --setupFiles a.js b.js`, `--setupFilesAfterEnv`, `--snapshotSerializers` | each file, as the configuration field of the same name |
//! | `jest --globalSetup x`, `--globalTeardown`, `--testEnvironment`/`--env`, `--resolver`, `--testRunner`, `--runner`, `--snapshotResolver`, `--testSequencer`, `--dependencyExtractor`, `--filter`, `--preset` | the module |
//! | `jest --config x`, `-c x`, `vitest --config x`, `-c x` | another configuration: its files, and what it names (setup files, environment, transforms) |
//! | `vitest --environment x` | a custom environment's package |
//! | `NODE_OPTIONS='--require ./pre.js'` (`-r`, `--import`, `--loader`) in front of the runner, through `cross-env` or `env`, or exported by a command before it; `node --require ./pre.js node_modules/.bin/jest` | the module, in the runner's process and in its workers |
//!
//! Options are read as the runners' own parsers read them: `--name value`,
//! `--name=value`, `--kebab-name`, a short option alone, with `=`, at the end
//! of a group of short options (`-ic x`) or with a value that starts with a
//! path character (`-c./x.js`); a list option takes every word up to the next
//! option. Quotes are the shell's.
//!
//! The files become inputs of every test of the projects that the command's
//! run executes ([`apply`]): the projects of the configuration the command
//! names, or, when it names none, of the one the runner finds from the
//! command's directory upwards. A configuration that the command names and
//! that is not the one the tests' own discovery finds (`--config
//! jest.ci.config.js` next to a `jest.config.js`) adds its inputs to the
//! projects of the discovered one: the same test files then run under either,
//! and depend on both.
//!
//! What a command adds is only added. Another script, or a run that no script
//! describes, starts the same tests without it, so a file that a command names
//! takes nothing away from them: a mock that such a setup file registers does
//! not stand in for the real module
//! ([`crate::inputs::GlobalInputs::some_runs`]).
//!
//! The scripts are those of the manifests in the configuration's directory and
//! above it, up to the repository. They are read without a record (a manifest
//! changes with every dependency entry); whoever keeps what is computed from
//! them keys it by [`manifest_commands`].
//!
//! Not read: a script that reaches the runner through another script with
//! more arguments (`pnpm test -- --setupFiles x`), a command inside a shell
//! or JS file, and a manifest below the configuration's directory.

use std::path::{Path, PathBuf};

use turborepo_trace_core::UncertaintyKind;

use crate::{
    Framework,
    fsx::{self, PathFsx},
    inputs::{FrameworkInputs, FrameworkUncertainty, InputRef, InputRole, Target},
    nodetest,
};

/// What one command of a script adds to a run of `framework`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RunnerCommand {
    /// `jest` or `vitest`.
    pub framework: &'static str,
    /// The directory the command runs in, relative to the script's manifest
    /// (`""` for its directory); `None` after a `cd` that is not followed.
    pub cwd: Option<String>,
    /// The configuration the command names.
    pub config: Option<String>,
    /// The root the command names (jest `--rootDir`, vitest `--root`).
    pub root: Option<String>,
    /// Modules the command names, as the configuration field of that role
    /// would.
    pub files: Vec<(InputRole, String)>,
    /// Modules preloaded into the runner's process.
    pub preloads: Vec<String>,
    /// Options whose value is computed when the script runs.
    pub computed: Vec<String>,
}

impl RunnerCommand {
    /// Whether the command adds nothing to what its configuration says.
    fn is_plain(&self) -> bool {
        self.config.is_none()
            && self.files.is_empty()
            && self.preloads.is_empty()
            && self.computed.is_empty()
    }
}

/// How an option takes its value.
#[derive(Copy, Clone, PartialEq, Eq)]
enum Takes {
    /// One word.
    One(Field),
    /// Every word up to the next option.
    Many(InputRole),
}

/// What a one-word option is.
#[derive(Copy, Clone, PartialEq, Eq)]
enum Field {
    Config,
    Root,
    Module(InputRole),
    /// jest `--testEnvironment` (a short name stands for a package).
    JestEnvironment,
    /// jest `--preset` (a package's `jest-preset` file).
    JestPreset,
    /// vitest `--environment` (a name that is not built in is a package).
    VitestEnvironment,
}

/// The options of `framework` that name files, by their camel-case name.
fn option(framework: &str, name: &str) -> Option<Takes> {
    use Field::*;
    use InputRole::*;
    Some(match (framework, name) {
        (_, "config") => Takes::One(Field::Config),
        ("jest", "rootDir") | ("vitest", "root") => Takes::One(Root),
        ("jest", "setupFiles") => Takes::Many(SetupFile),
        ("jest", "setupFilesAfterEnv") => Takes::Many(SetupFileAfterEnv),
        ("jest", "snapshotSerializers") => Takes::Many(SetupFile),
        ("jest", "globalSetup") => Takes::One(Module(GlobalSetup)),
        ("jest", "globalTeardown") => Takes::One(Module(GlobalTeardown)),
        ("jest", "testEnvironment" | "env") => Takes::One(JestEnvironment),
        ("jest", "resolver") => Takes::One(Module(Resolver)),
        ("jest", "testRunner") => Takes::One(Module(TestRunner)),
        ("jest", "snapshotResolver") => Takes::One(Module(SnapshotResolver)),
        ("jest", "runner" | "testSequencer" | "dependencyExtractor" | "filter") => {
            Takes::One(Module(SetupFile))
        }
        ("jest", "preset") => Takes::One(JestPreset),
        ("vitest", "environment") => Takes::One(VitestEnvironment),
        _ => return None,
    })
}

/// The short options that take a value.
fn short(framework: &str, letter: char) -> Option<&'static str> {
    match (framework, letter) {
        (_, 'c') => Some("config"),
        ("vitest", 'r') => Some("root"),
        _ => None,
    }
}

/// `setup-files-after-env` as `setupFilesAfterEnv`.
fn camel(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut up = false;
    for c in name.chars() {
        if c == '-' {
            up = true;
        } else if up {
            out.extend(c.to_uppercase());
            up = false;
        } else {
            out.push(c);
        }
    }
    out
}

/// The module requests that Node options preload (`--require x`, `-r x`,
/// `--import=x`, `--loader x`), from words.
fn node_preloads<'a>(words: impl Iterator<Item = &'a str>, out: &mut Vec<String>) {
    let mut take = false;
    for w in words {
        if take {
            take = false;
            if !out.iter().any(|x| x == w) {
                out.push(w.to_owned());
            }
            continue;
        }
        let (name, value) = match w.split_once('=') {
            Some((n, v)) => (n, Some(v)),
            None => (w, None),
        };
        if !matches!(
            name,
            "-r" | "--require" | "--import" | "--loader" | "--experimental-loader"
        ) {
            continue;
        }
        match value {
            Some(v) if !v.is_empty() => {
                if !out.iter().any(|x| x == v) {
                    out.push(v.to_owned());
                }
            }
            Some(_) => {}
            None => take = true,
        }
    }
}

/// The runner a program word names.
fn runner(word: &str) -> Option<&'static str> {
    match nodetest::base_name(word) {
        "jest" | "jest.js" => Some("jest"),
        "vitest" | "vitest.mjs" | "vitest.js" => Some("vitest"),
        _ => None,
    }
}

/// What the words of one simple command add to a run, when they start a
/// runner. `exported`: the `NODE_OPTIONS` that the commands before it left in
/// the environment (text, computed).
pub fn parse(words: &[(String, bool)], exported: Option<&(String, bool)>) -> Option<RunnerCommand> {
    let at = words.iter().position(|(w, _)| runner(w).is_some())?;
    let framework = runner(&words[at].0)?;
    let mut cmd = RunnerCommand {
        framework,
        cwd: Some(String::new()),
        ..RunnerCommand::default()
    };
    // In front of the runner: the environment, and the options of a `node` that
    // runs the runner's file.
    let before = &words[..at];
    let assigned = before
        .iter()
        .rev()
        .find(|(w, _)| nodetest::assignment(w) == Some("NODE_OPTIONS"))
        .map(|(w, dynamic)| (w.split_once('=').map_or("", |(_, v)| v), *dynamic));
    let options = assigned.or(exported.map(|(v, d)| (v.as_str(), *d)));
    if let Some((value, dynamic)) = options {
        if dynamic {
            cmd.computed.push("NODE_OPTIONS".to_owned());
        }
        node_preloads(value.split_whitespace(), &mut cmd.preloads);
    }
    if before.iter().any(|(_, dynamic)| *dynamic)
        && !cmd.computed.iter().any(|c| c == "NODE_OPTIONS")
    {
        // A computed word in front may be the environment (`env $VARS jest`).
        let assigns_computed = before.iter().any(|(w, dynamic)| {
            *dynamic && nodetest::assignment(w).is_none() && !w.starts_with('-')
        });
        if assigns_computed {
            cmd.computed.push("NODE_OPTIONS".to_owned());
        }
    }
    node_preloads(
        before
            .iter()
            .filter(|(w, _)| nodetest::assignment(w).is_none())
            .map(|(w, _)| w.as_str()),
        &mut cmd.preloads,
    );
    // The runner's own options.
    let after = &words[at + 1..];
    let mut i = 0;
    let set = |cmd: &mut RunnerCommand, name: &str, takes: Takes, value: &str, dynamic: bool| {
        if dynamic {
            if !cmd.computed.iter().any(|c| c == name) {
                cmd.computed.push(name.to_owned());
            }
            return;
        }
        match takes {
            Takes::One(Field::Config) => cmd.config = Some(value.to_owned()),
            Takes::One(Field::Root) => cmd.root = Some(value.to_owned()),
            Takes::One(Field::Module(role)) | Takes::Many(role) => {
                cmd.files.push((role, value.to_owned()))
            }
            Takes::One(Field::JestEnvironment) => cmd
                .files
                .push((InputRole::TestEnvironment, crate::jest::env_request(value))),
            Takes::One(Field::JestPreset) => {
                let request = if crate::common::is_path_request(value) || value.starts_with('<') {
                    format!("{}/jest-preset", value.trim_end_matches('/'))
                } else {
                    format!("{value}/jest-preset")
                };
                cmd.files.push((InputRole::Preset, request));
            }
            Takes::One(Field::VitestEnvironment) => {
                if !matches!(value, "node" | "jsdom" | "happy-dom" | "edge-runtime") {
                    cmd.files.push((
                        InputRole::TestEnvironment,
                        format!("vitest-environment-{value}"),
                    ));
                }
            }
        }
    };
    while i < after.len() {
        let (word, dynamic) = (&after[i].0, after[i].1);
        i += 1;
        if word == "--" {
            break;
        }
        let (name, takes, inline): (String, Takes, Option<&str>) = if let Some(long) =
            word.strip_prefix("--")
        {
            let (name, inline) = match long.split_once('=') {
                Some((n, v)) => (n, Some(v)),
                None => (long, None),
            };
            let name = camel(name);
            match option(framework, &name) {
                Some(takes) => (name, takes, inline),
                None => continue,
            }
        } else if let Some(group) = word.strip_prefix('-') {
            // A group of short options: the one that takes a value is read with what
            // follows it (`-c=x`, `-c./x`), or, at the end of the group, the next word.
            let letters: Vec<char> = group.chars().collect();
            let mut found = None;
            for (j, &letter) in letters.iter().enumerate() {
                let Some(name) = short(framework, letter) else {
                    if !letter.is_ascii_alphanumeric() {
                        break;
                    }
                    continue;
                };
                let rest_at: usize = letters[..=j].iter().map(|c| c.len_utf8()).sum();
                let rest = &group[rest_at..];
                if let Some(value) = rest.strip_prefix('=') {
                    found = Some((name, Some(value)));
                } else if rest.is_empty() {
                    found = Some((name, None));
                } else if !rest.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_') {
                    found = Some((name, Some(rest)));
                } else {
                    // Followed by more letters: a flag here.
                    continue;
                }
                break;
            }
            match found.and_then(|(name, inline)| Some((name, option(framework, name)?, inline))) {
                Some((name, takes, inline)) => (name.to_owned(), takes, inline),
                None => continue,
            }
        } else {
            continue;
        };
        match (takes, inline) {
            (_, Some(value)) => set(&mut cmd, &name, takes, value, dynamic),
            (Takes::One(_), None) => {
                if let Some((value, d)) = after.get(i).filter(|(w, _)| !w.starts_with('-')) {
                    set(&mut cmd, &name, takes, value, *d);
                    i += 1;
                }
            }
            (Takes::Many(_), None) => {
                while let Some((value, d)) = after.get(i).filter(|(w, _)| !w.starts_with('-')) {
                    set(&mut cmd, &name, takes, value, *d);
                    i += 1;
                }
            }
        }
    }
    Some(cmd)
}

/// The runner commands of a script's text that add something to their run.
pub fn script_commands(text: &str) -> Vec<RunnerCommand> {
    let mut out = Vec::new();
    // Where the commands run, relative to the manifest; `None` once a `cd` is not
    // followed.
    let mut cwd = Some(PathBuf::new());
    let mut exported: Option<(String, bool)> = None;
    for simple in nodetest::commands(text) {
        let words = &simple.words;
        let Some((first, _)) = words.first() else {
            continue;
        };
        if first == "cd" {
            cwd = match (&cwd, words.get(1)) {
                (Some(at), Some((to, false))) if !to.starts_with('/') && !to.starts_with('~') => {
                    Some(at.join(to))
                }
                _ => None,
            };
            continue;
        }
        // `export NODE_OPTIONS=…`, or the assignment alone.
        let assigns = words
            .iter()
            .skip(usize::from(first == "export"))
            .all(|(w, _)| nodetest::assignment(w).is_some());
        if assigns {
            for (w, dynamic) in words {
                if nodetest::assignment(w) == Some("NODE_OPTIONS") {
                    let value = w.split_once('=').map_or("", |(_, v)| v);
                    exported = Some((value.to_owned(), *dynamic));
                }
            }
            continue;
        }
        if let Some(mut cmd) = parse(words, exported.as_ref()) {
            cmd.cwd = cwd.as_ref().map(|c| c.to_string_lossy().replace('\\', "/"));
            if cmd.cwd.is_none() {
                cmd.computed.push("cd".to_owned());
            }
            if !cmd.is_plain() && !out.contains(&cmd) {
                out.push(cmd);
            }
        }
    }
    out
}

/// The runner commands of the scripts of the `package.json` at `manifest` that
/// add something to their run ([`script_commands`]).
pub fn manifest_commands(manifest: &Path) -> Vec<RunnerCommand> {
    // Not recorded as a read: see the module docs.
    let nodetest::Unrecorded::Bytes(bytes) = nodetest::read_unrecorded(manifest) else {
        return Vec::new();
    };
    // (Most manifests start no such runner: the text says so without a parse.)
    let has = |w: &[u8]| bytes.windows(w.len()).any(|x| x == w);
    if !has(b"jest") && !has(b"vitest") {
        return Vec::new();
    }
    let Ok(json) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return Vec::new();
    };
    let Some(scripts) = json.get("scripts").and_then(|s| s.as_object()) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for text in scripts.values().filter_map(|t| t.as_str()) {
        for cmd in script_commands(text) {
            if !out.contains(&cmd) {
                out.push(cmd);
            }
        }
    }
    out
}

/// A module the command names, from `base`: a path as a path request, a name
/// as a package unless a file of that name is there.
fn target(value: &str, base: &Path, root: &Path) -> Target {
    if let Some(rest) = value.strip_prefix("<rootDir>") {
        return Target::Module {
            request: format!("./{}", rest.trim_start_matches('/')),
            from_dir: root.to_path_buf(),
        };
    }
    if value.starts_with('/') {
        // An absolute path: a file of the tree only when it is written as one.
        return Target::Path(fsx::normalize(Path::new(value)));
    }
    let request = if crate::common::is_path_request(value) || !base.join(value).fx_is_file() {
        value.to_owned()
    } else {
        format!("./{value}")
    };
    Target::Module {
        request,
        from_dir: base.to_path_buf(),
    }
}

/// Adds what the scripts above `config` make its runs load to the projects of
/// `out` (the loaded `config`; module docs). `plain` loads another
/// configuration of the framework without this step. `first` names the files
/// that the runner takes in a directory before the framework's configuration
/// names (a `vitest.workspace.*`): the run of a command that starts there is
/// the run of the projects that file lists, so the command adds to `config`
/// when `config` is the configuration of one of them: the one a project
/// names, the one found from the directory of a project that has none of its
/// own, or the configuration next to the file.
pub fn apply(
    fw: &dyn Framework,
    first: &[&str],
    config: &Path,
    plain: &dyn Fn(&Path) -> FrameworkInputs,
    out: &mut FrameworkInputs,
) {
    let Some(dir) = config.parent() else {
        return;
    };
    // Up to the repository root where it is known; else through the directories
    // that have a manifest, from the configuration's up (nothing above the tree
    // is asked about).
    let manifests: Vec<PathBuf> = match fsx::base() {
        Some(stop) => dir
            .ancestors()
            .take_while(|d| d.starts_with(&stop))
            .map(|d| d.join("package.json"))
            .collect(),
        None => dir
            .ancestors()
            .map(|d| d.join("package.json"))
            .take_while(|m| m.fx_is_file())
            .collect(),
    };
    let Some(top) = manifests.last().and_then(|m| m.parent()) else {
        return;
    };
    // The configuration the runner finds from a directory: the nearest one at or
    // above it.
    let find = |from: &Path| -> Option<PathBuf> {
        from.ancestors()
            .take_while(|d| d.starts_with(top))
            .find_map(|d| {
                first
                    .iter()
                    .chain(fw.config_file_names())
                    .copied()
                    .chain(["package.json"])
                    .map(|n| d.join(n))
                    .find(|p| p.fx_is_file() && fw.is_config_file(p))
            })
    };
    // Per file of `first`: whether it lists `config` as a project.
    let mut lists: std::collections::HashMap<PathBuf, bool> = std::collections::HashMap::new();
    for manifest in &manifests {
        let commands = manifest_commands(manifest);
        let Some(manifest_dir) = manifest.parent() else {
            continue;
        };
        for cmd in commands.iter().filter(|c| c.framework == fw.id()) {
            let cwd = match &cmd.cwd {
                Some(rel) => fsx::normalize(&manifest_dir.join(rel)),
                None => manifest_dir.to_path_buf(),
            };
            let from = match &cmd.root {
                Some(root) => fsx::normalize(&cwd.join(root)),
                None => cwd.clone(),
            };
            // Whether the run that starts at `from` executes the projects of
            // `config`: it finds `config` itself, or a file that lists it.
            let found = find(&from);
            let runs_config = match &found {
                Some(f) if f == config => true,
                Some(f) => {
                    let name = f.file_name().and_then(|n| n.to_str()).unwrap_or("");
                    first.contains(&name)
                        // The configuration next to the file is the root configuration
                        // of the same run.
                        && (f.parent() == Some(dir)
                            || *lists.entry(f.clone()).or_insert_with(|| {
                                let listed = plain(f);
                                // A list that is not known in full may name any
                                // configuration below it.
                                let open = !listed.uncertainties.is_empty()
                                    || listed.projects.iter().any(|p| !p.uncertainties.is_empty());
                                (open && f.parent().is_some_and(|d| config.starts_with(d)))
                                    || listed.projects.iter().any(|p| match &p.config_file {
                                        Some(c) => c == config,
                                        // A project without a configuration of its own (a
                                        // directory): its tests are those of the
                                        // configuration found from it.
                                        None => {
                                            fw.config_for(&p.root_dir.join("_")).as_deref()
                                                == Some(config)
                                        }
                                    })
                            }))
                }
                None => false,
            };
            let named = cmd.config.as_ref().map(|c| fsx::normalize(&cwd.join(c)));
            let other = match &named {
                // A configuration outside the tree is not read: nothing of it is a
                // file of the repository.
                Some(named) if !named.starts_with(top) => {
                    if !runs_config {
                        continue;
                    }
                    None
                }
                Some(named) if named == config => None,
                Some(named) if runs_config => Some(named.clone()),
                Some(_) => continue,
                None if runs_config => None,
                None => continue,
            };
            let mut entries: Vec<(InputRef, bool)> = Vec::new();
            let mut config_files: Vec<PathBuf> = Vec::new();
            let mut js_entries: Vec<PathBuf> = Vec::new();
            let mut reads: Vec<PathBuf> = Vec::new();
            let mut probes: Vec<PathBuf> = Vec::new();
            if let Some(other) = other {
                if other.fx_is_file() {
                    let loaded = plain(&other);
                    out.uncertainties.extend(loaded.uncertainties);
                    for p in loaded.projects {
                        entries.extend(p.global.entries.into_iter().map(|e| (e, false)));
                        config_files.extend(p.global.config_files);
                        js_entries.extend(p.global.js_entries);
                        reads.extend(p.global.reads);
                        probes.extend(p.global.probes);
                        out.uncertainties.extend(p.uncertainties);
                    }
                } else {
                    probes.push(other);
                }
            }
            for name in &cmd.computed {
                out.uncertainties.push(FrameworkUncertainty {
                    kind: UncertaintyKind::ComputedSpecifier,
                    file: manifest.clone(),
                    line: 0,
                    field: None,
                    detail: format!(
                        "a script starts {} with a computed {name}: what it loads is not known",
                        fw.id()
                    ),
                });
            }
            for p in &mut out.projects {
                // Only this command's runs load what it adds: an entry that the
                // configuration does not name itself is one of some runs.
                let mut add = |e: InputRef| {
                    if !p.global.entries.contains(&e) {
                        p.global.some_runs.push(e.clone());
                        p.global.entries.push(e);
                    }
                };
                for (e, _) in &entries {
                    add(e.clone());
                }
                let inside = |value: &str| {
                    !value.starts_with('/') || fsx::normalize(Path::new(value)).starts_with(top)
                };
                for (role, value) in cmd.files.iter().filter(|(_, v)| inside(v)) {
                    // Relative to the project's root, as the configuration field; and to
                    // the command's directory, when that is another place.
                    add(InputRef {
                        role: *role,
                        target: target(value, &p.root_dir, &p.root_dir),
                    });
                    if cwd != p.root_dir && !value.starts_with('<') {
                        add(InputRef {
                            role: *role,
                            target: target(value, &cwd, &p.root_dir),
                        });
                    }
                }
                for value in cmd.preloads.iter().filter(|v| inside(v)) {
                    add(InputRef {
                        role: InputRole::SetupFile,
                        target: target(value, &cwd, &p.root_dir),
                    });
                }
                for (list, more) in [
                    (&mut p.global.config_files, &config_files),
                    (&mut p.global.js_entries, &js_entries),
                    (&mut p.global.reads, &reads),
                    (&mut p.global.probes, &probes),
                ] {
                    for x in more {
                        if !list.contains(x) {
                            list.push(x.clone());
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn one(text: &str) -> RunnerCommand {
        let mut all = script_commands(text);
        assert_eq!(all.len(), 1, "{text}: {all:?}");
        all.remove(0)
    }

    #[test]
    fn a_configuration_is_named_in_every_spelling() {
        for text in [
            "jest --config jest.ci.config.js",
            "jest --config=jest.ci.config.js",
            "jest -c jest.ci.config.js",
            "jest -c=jest.ci.config.js",
            "jest -ic jest.ci.config.js",
            "jest \"--config\" jest.ci.config.js",
            "jest '--config=jest.ci.config.js'",
            "jest --runInBand --config jest.ci.config.js --ci",
            "npx jest --config jest.ci.config.js",
            "cross-env CI=1 jest -c jest.ci.config.js",
            "node node_modules/.bin/jest -c jest.ci.config.js",
        ] {
            assert_eq!(
                one(text).config.as_deref(),
                Some("jest.ci.config.js"),
                "{text}"
            );
        }
        assert_eq!(one("jest -c./x.js").config.as_deref(), Some("./x.js"));
        assert_eq!(
            one("vitest run -c v.config.ts").config.as_deref(),
            Some("v.config.ts")
        );
        assert_eq!(
            one("vitest run --root pkg --config=v.config.ts")
                .root
                .as_deref(),
            Some("pkg")
        );
        // A group whose `c` is followed by letters names no configuration.
        assert!(script_commands("jest -ci").is_empty());
        assert!(script_commands("jest --ci --coverage").is_empty());
        assert!(script_commands("echo done").is_empty());
    }

    #[test]
    fn setup_files_and_modules_are_read() {
        use InputRole::*;
        assert_eq!(
            one("jest --setupFilesAfterEnv ./a.js ./b.js --ci").files,
            [
                (SetupFileAfterEnv, "./a.js".into()),
                (SetupFileAfterEnv, "./b.js".into())
            ]
        );
        assert_eq!(
            one("jest --setup-files=./a.js").files,
            [(SetupFile, "./a.js".into())]
        );
        assert_eq!(
            one("jest --globalSetup ./g.js --globalTeardown=./t.js").files,
            [
                (GlobalSetup, "./g.js".into()),
                (GlobalTeardown, "./t.js".into())
            ]
        );
        assert_eq!(
            one("jest --env=jsdom").files,
            [(TestEnvironment, "jest-environment-jsdom".into())]
        );
        assert_eq!(
            one("jest --setupFiles $SETUP").computed,
            ["setupFiles".to_owned()]
        );
    }

    #[test]
    fn preloads_of_the_environment_are_read() {
        for text in [
            "NODE_OPTIONS=--require=./pre.js jest",
            "NODE_OPTIONS='-r ./pre.js --max-old-space-size=4096' jest --ci",
            "NODE_OPTIONS='--import ./pre.js' vitest run",
            "cross-env NODE_OPTIONS=--require=./pre.js jest",
            "export NODE_OPTIONS=--require=./pre.js && jest",
            "node --require ./pre.js node_modules/.bin/jest",
        ] {
            assert_eq!(one(text).preloads, ["./pre.js".to_owned()], "{text}");
        }
        assert_eq!(
            one("cd sub && NODE_OPTIONS=--require=./pre.js jest")
                .cwd
                .as_deref(),
            Some("sub")
        );
        assert_eq!(
            one("cd $DIR && jest --setupFiles ./a.js").computed,
            ["cd".to_owned()]
        );
    }
}
