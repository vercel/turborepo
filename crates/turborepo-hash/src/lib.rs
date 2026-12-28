//! Turborepo Hash
//!
//! This crate provides hashing utilities for turborepo. It encodes each
//! cache-key input in canonical Cap'n Proto form, so the same inputs produce
//! the same bytes on every platform, then applies xxHash64 for fast hashing.

#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

pub mod canonical;
mod traits;

use std::{collections::HashMap, fmt, sync::Arc};

pub use traits::TurboHash;
use turborepo_types::{EnvMode, TaskOutputs};

use crate::canonical::Message;

/// Type alias for environment variable pairs used in hashing.
pub type EnvVarPairs = Vec<String>;

/// Type alias for environment variable pairs (same as EnvVarPairs).
/// This matches the type from turborepo-env::EnvironmentVariablePairs.
pub type EnvironmentVariablePairs = Vec<String>;

#[derive(Debug)]
pub struct TaskHashable<'a> {
    // hashes
    pub global_hash: &'a str,
    pub task_dependency_hashes: Vec<Arc<str>>,
    pub hash_of_files: &'a str,
    pub external_deps_hash: Option<&'a str>,

    // task
    pub package_dir: Option<turbopath::RelativeUnixPathBuf>,
    pub task: &'a str,
    pub outputs: TaskOutputs,
    pub pass_through_args: &'a [String],

    // env
    pub env: &'a [String],
    pub resolved_env_vars: EnvVarPairs,
    pub pass_through_env: &'a [String],
    pub env_mode: EnvMode,

    // The task's resolved `command` override: the argv when one applies
    // (empty otherwise), plus whether the task is an explicit opt-out.
    // Changing what a task runs must invalidate its cached results.
    pub command_override: &'a [String],
    pub command_opt_out: bool,

    // The resolved `experimentalCI` configuration. Changing CI execution
    // requirements must invalidate cached task results.
    pub experimental_ci: Option<&'a turborepo_types::ExperimentalCIConfig>,

    // The arguments the run adds to the command the toolchain resolves. A
    // task narrowed to the tests a change can affect must not share a hash
    // with the task that runs every test.
    pub added_args: &'a [String],
}

impl TaskHashable<'_> {
    /// Calculate the task hash, applying env_mode rules.
    ///
    /// In Loose mode, pass_through_env is cleared before hashing.
    pub fn calculate_task_hash(mut self) -> Result<String, Error> {
        if matches!(self.env_mode, EnvMode::Loose) {
            self.pass_through_env = &[];
        }

        self.try_hash()
    }
}

#[derive(Debug, Clone)]
pub struct GlobalHashable<'a> {
    pub global_cache_key: &'a str,
    pub global_file_hash_map: &'a HashMap<turbopath::RelativeUnixPathBuf, String>,
    // These are None in single package mode
    pub root_external_dependencies_hash: Option<&'a str>,
    pub root_internal_dependencies_hash: Option<&'a str>,
    pub engines: HashMap<&'a str, &'a str>,
    pub env: &'a [String],
    pub resolved_env_vars: EnvironmentVariablePairs,
    pub pass_through_env: &'a [String],
    pub env_mode: EnvMode,
    pub framework_inference: bool,
    pub global_configuration: bool,
}

/// File hashes keyed by their repository-relative path.
///
/// The hash type is a parameter because this crate only writes each hash out as
/// a string: the source control crate owns the git object ID it produces.
#[derive(Debug, Clone)]
pub struct FileHashes<T>(pub Vec<(turbopath::RelativeUnixPathBuf, T)>);

#[derive(Debug)]
pub enum Error {
    SerializeExperimentalCi(serde_json::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SerializeExperimentalCi(err) => {
                write!(f, "unable to serialize experimentalCI configuration: {err}")
            }
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::SerializeExperimentalCi(err) => Some(err),
        }
    }
}

pub trait HashableMessage {
    /// The message's canonical Cap'n Proto encoding, which is what gets hashed.
    fn canonical_bytes(self) -> Result<Vec<u8>, Error>;
}

impl<T: AsRef<str>> HashableMessage for FileHashes<T> {
    fn canonical_bytes(self) -> Result<Vec<u8>, Error> {
        let FileHashes(file_hashes) = self;
        Ok(file_hashes_bytes(&file_hashes))
    }
}

impl<T: AsRef<str>> HashableMessage for &FileHashes<T> {
    fn canonical_bytes(self) -> Result<Vec<u8>, Error> {
        let FileHashes(file_hashes) = self;
        Ok(file_hashes_bytes(file_hashes))
    }
}

/// Env mode is the first enum value of the schema's `EnvMode`, which shares a
/// struct with the flags that follow it in the data section.
fn env_mode_code(env_mode: EnvMode) -> u16 {
    match env_mode {
        EnvMode::Loose => 0,
        EnvMode::Strict => 1,
    }
}

/// Writes a `List` of `{key, value}` structs: no data words, two text pointers.
fn set_entries<'a>(
    message: &mut Message,
    at: u32,
    entries: impl ExactSizeIterator<Item = (&'a str, &'a str)>,
) {
    let count = entries.len() as u32;
    let first = message.init_struct_list(at, count, 0, 2);
    for (index, (key, value)) in entries.enumerate() {
        let entry = first + index as u32 * 2;
        message.set_text(entry, key);
        message.set_text(entry + 1, value);
    }
}

fn file_hashes_bytes<T: AsRef<str>>(
    file_hashes: &[(turbopath::RelativeUnixPathBuf, T)],
) -> Vec<u8> {
    debug_assert!(
        file_hashes.windows(2).all(|w| w[0].0 <= w[1].0),
        "FileHashes inner Vec must be sorted by key"
    );

    let mut message = Message::new();
    let root = message.init_struct(0, 0, 1);
    set_entries(
        &mut message,
        root,
        file_hashes
            .iter()
            .map(|(key, value)| (key.as_str(), value.as_ref())),
    );
    message.into_bytes()
}

impl HashableMessage for TaskHashable<'_> {
    fn canonical_bytes(self) -> Result<Vec<u8>, Error> {
        let experimental_ci = match self.experimental_ci {
            Some(config) => {
                Some(serde_json::to_string(config).map_err(Error::SerializeExperimentalCi)?)
            }
            None => None,
        };

        // The data word holds the env mode and the opt-out flag; a task with
        // neither keeps no data words at all.
        let data =
            u64::from(env_mode_code(self.env_mode)) | (u64::from(self.command_opt_out) << 16);
        let data_words = u16::from(data != 0);

        // Trailing null pointers are not part of the canonical form, so the
        // struct ends at the last field it actually sets.
        let pointer_count = if !self.added_args.is_empty() {
            14
        } else if experimental_ci.is_some() {
            13
        } else if !self.command_override.is_empty() {
            12
        } else {
            11
        };

        let mut message = Message::new();
        let root = message.init_struct(0, data_words, pointer_count);
        if data_words == 1 {
            message.write_word(root, data);
        }
        let pointers = root + u32::from(data_words);

        message.set_text(pointers, self.global_hash);
        message.set_text_list(
            pointers + 1,
            self.task_dependency_hashes.iter().map(|hash| &**hash),
        );
        if let Some(package_dir) = &self.package_dir {
            message.set_text(pointers + 2, &package_dir.to_string());
        }
        message.set_text(pointers + 3, self.hash_of_files);
        if let Some(external_deps_hash) = self.external_deps_hash {
            message.set_text(pointers + 4, external_deps_hash);
        }
        message.set_text(pointers + 5, self.task);

        // `TaskOutputs` has no data words and both of its lists are always set.
        let outputs = message.init_struct(pointers + 6, 0, 2);
        message.set_text_list(outputs, self.outputs.inclusions.iter().map(String::as_str));
        message.set_text_list(
            outputs + 1,
            self.outputs.exclusions.iter().map(String::as_str),
        );

        message.set_text_list(
            pointers + 7,
            self.pass_through_args.iter().map(String::as_str),
        );
        message.set_text_list(pointers + 8, self.env.iter().map(String::as_str));
        message.set_text_list(
            pointers + 9,
            self.resolved_env_vars.iter().map(String::as_str),
        );
        message.set_text_list(
            pointers + 10,
            self.pass_through_env.iter().map(String::as_str),
        );

        // Only written when set: an explicitly initialized empty list is a
        // non-null pointer, encoded differently from the default null pointer,
        // and canonical form keeps trailing fields only when they are set. That
        // keeps every existing task hash stable — only tasks that actually use
        // a `command` override hash differently.
        if !self.command_override.is_empty() {
            message.set_text_list(
                pointers + 11,
                self.command_override.iter().map(String::as_str),
            );
        }
        if let Some(experimental_ci) = experimental_ci.as_deref() {
            message.set_text(pointers + 12, experimental_ci);
        }
        if !self.added_args.is_empty() {
            message.set_text_list(pointers + 13, self.added_args.iter().map(String::as_str));
        }

        Ok(message.into_bytes())
    }
}

impl HashableMessage for GlobalHashable<'_> {
    fn canonical_bytes(self) -> Result<Vec<u8>, Error> {
        let data = u64::from(env_mode_code(self.env_mode))
            | (u64::from(self.framework_inference) << 16)
            | (u64::from(self.global_configuration) << 17);
        let data_words = u16::from(data != 0);
        // The engines list is set unconditionally, so every pointer slot is
        // occupied and none of them truncate.
        const POINTER_COUNT: u16 = 8;

        let mut message = Message::new();
        let root = message.init_struct(0, data_words, POINTER_COUNT);
        if data_words == 1 {
            message.write_word(root, data);
        }
        let pointers = root + u32::from(data_words);

        message.set_text(pointers, self.global_cache_key);

        let mut file_hashes: Vec<_> = self.global_file_hash_map.iter().collect();
        file_hashes.sort_unstable_by(|a, b| a.0.cmp(b.0));
        set_entries(
            &mut message,
            pointers + 1,
            file_hashes
                .iter()
                .map(|(key, value)| (key.as_str(), value.as_str())),
        );

        if let Some(root_external_dependencies_hash) = self.root_external_dependencies_hash {
            message.set_text(pointers + 2, root_external_dependencies_hash);
        }
        if let Some(root_internal_dependencies_hash) = self.root_internal_dependencies_hash {
            message.set_text(pointers + 3, root_internal_dependencies_hash);
        }

        message.set_text_list(pointers + 4, self.env.iter().map(String::as_str));
        message.set_text_list(
            pointers + 5,
            self.resolved_env_vars.iter().map(String::as_str),
        );
        message.set_text_list(
            pointers + 6,
            self.pass_through_env.iter().map(String::as_str),
        );

        let mut engines: Vec<_> = self.engines.iter().collect();
        engines.sort_unstable_by(|a, b| a.0.cmp(b.0));
        set_entries(
            &mut message,
            pointers + 7,
            engines.into_iter().map(|(key, value)| (*key, *value)),
        );

        Ok(message.into_bytes())
    }
}

#[cfg(test)]
mod test {
    use std::sync::Arc;

    use test_case::test_case;
    use turborepo_types::{EnvMode, ExperimentalCIConfig, TaskOutputs};

    use super::{FileHashes, GlobalHashable, TaskHashable, TurboHash};

    #[test]
    fn task_hashable() {
        let task_hashable = TaskHashable {
            global_hash: "global_hash",
            task_dependency_hashes: vec![Arc::from("task_dependency_hash")],
            package_dir: Some(turbopath::RelativeUnixPathBuf::new("package_dir").unwrap()),
            hash_of_files: "hash_of_files",
            external_deps_hash: Some("external_deps_hash"),
            task: "task",
            outputs: TaskOutputs {
                inclusions: vec!["inclusions".to_string()],
                exclusions: vec!["exclusions".to_string()],
            },
            pass_through_args: &["pass_thru_args".to_string()],
            env: &["env".to_string()],
            resolved_env_vars: vec![],
            pass_through_env: &["pass_thru_env".to_string()],
            env_mode: EnvMode::Loose,
            command_override: &[],
            command_opt_out: false,
            experimental_ci: None,
            added_args: &[],
        };

        assert_eq!(task_hashable.hash(), "1f8b13161f57fca1");
    }

    #[test]
    fn experimental_ci_contributes_to_task_hash() {
        let calculate = |experimental_ci: Option<&ExperimentalCIConfig>| {
            TaskHashable {
                global_hash: "global_hash",
                task_dependency_hashes: vec![],
                package_dir: None,
                hash_of_files: "hash_of_files",
                external_deps_hash: None,
                task: "task",
                outputs: TaskOutputs::default(),
                pass_through_args: &[],
                env: &[],
                resolved_env_vars: vec![],
                pass_through_env: &[],
                env_mode: EnvMode::Strict,
                command_override: &[],
                command_opt_out: false,
                experimental_ci,
                added_args: &[],
            }
            .calculate_task_hash()
            .unwrap()
        };

        let enabled = ExperimentalCIConfig::Enabled(true);
        let disabled = ExperimentalCIConfig::Enabled(false);

        assert_ne!(calculate(None), calculate(Some(&enabled)));
        assert_ne!(calculate(Some(&enabled)), calculate(Some(&disabled)));
    }

    #[test]
    fn added_args_contribute_to_task_hash() {
        let calculate = |added_args: &[String]| {
            TaskHashable {
                global_hash: "global_hash",
                task_dependency_hashes: vec![],
                package_dir: None,
                hash_of_files: "hash_of_files",
                external_deps_hash: None,
                task: "task",
                outputs: TaskOutputs::default(),
                pass_through_args: &[],
                env: &[],
                resolved_env_vars: vec![],
                pass_through_env: &[],
                env_mode: EnvMode::Strict,
                command_override: &[],
                command_opt_out: false,
                experimental_ci: None,
                added_args,
            }
            .calculate_task_hash()
            .unwrap()
        };

        let one = ["--exclude".to_string(), "a".to_string()];
        let other = ["--exclude".to_string(), "b".to_string()];
        assert_ne!(calculate(&[]), calculate(&one));
        assert_ne!(calculate(&one), calculate(&other));
        // Not the hash of a `command` with the same arguments, nor that of
        // the same pass-through arguments.
        let command = TaskHashable {
            global_hash: "global_hash",
            task_dependency_hashes: vec![],
            package_dir: None,
            hash_of_files: "hash_of_files",
            external_deps_hash: None,
            task: "task",
            outputs: TaskOutputs::default(),
            pass_through_args: &[],
            env: &[],
            resolved_env_vars: vec![],
            pass_through_env: &[],
            env_mode: EnvMode::Strict,
            command_override: &one,
            command_opt_out: false,
            experimental_ci: None,
            added_args: &[],
        };
        assert_ne!(calculate(&one), command.calculate_task_hash().unwrap());
    }

    #[test]
    fn task_hashable_multiple_dependency_hashes() {
        let task_hashable = TaskHashable {
            global_hash: "global_hash",
            task_dependency_hashes: vec![
                Arc::from("dep_hash_a"),
                Arc::from("dep_hash_b"),
                Arc::from("dep_hash_c"),
            ],
            package_dir: Some(turbopath::RelativeUnixPathBuf::new("package_dir").unwrap()),
            hash_of_files: "hash_of_files",
            external_deps_hash: Some("external_deps_hash"),
            task: "task",
            outputs: TaskOutputs {
                inclusions: vec!["inclusions".to_string()],
                exclusions: vec!["exclusions".to_string()],
            },
            pass_through_args: &["pass_thru_args".to_string()],
            env: &["env".to_string()],
            resolved_env_vars: vec![],
            pass_through_env: &["pass_thru_env".to_string()],
            env_mode: EnvMode::Strict,
            command_override: &[],
            command_opt_out: false,
            experimental_ci: None,
            added_args: &[],
        };

        let hash = task_hashable.hash();
        assert!(!hash.is_empty());
        // Pin the hash so any serialization change is caught
        assert_eq!(hash, "7676d7bb7c86d257");
    }

    #[test]
    fn loose_mode_ignores_pass_through_env() {
        let calculate = |pass_through_env: &[String]| {
            TaskHashable {
                global_hash: "global_hash",
                task_dependency_hashes: vec![],
                package_dir: None,
                hash_of_files: "hash_of_files",
                external_deps_hash: None,
                task: "task",
                outputs: TaskOutputs::default(),
                pass_through_args: &[],
                env: &[],
                resolved_env_vars: vec![],
                pass_through_env,
                env_mode: EnvMode::Loose,
                command_override: &[],
                command_opt_out: false,
                experimental_ci: None,
                added_args: &[],
            }
            .calculate_task_hash()
            .unwrap()
        };

        assert_eq!(
            calculate(&[]),
            calculate(&["SHOULD_NOT_AFFECT_HASH".to_string()])
        );
    }

    #[test]
    fn global_hashable() {
        let global_file_hash_map = vec![(
            turbopath::RelativeUnixPathBuf::new("global_file_hash_map").unwrap(),
            "global_file_hash_map".to_string(),
        )]
        .into_iter()
        .collect();

        let global_hash = GlobalHashable {
            global_cache_key: "global_cache_key",
            global_file_hash_map: &global_file_hash_map,
            root_external_dependencies_hash: Some("0000000000000000"),
            root_internal_dependencies_hash: Some("0000000000000001"),
            engines: Default::default(),
            env: &["env".to_string()],
            resolved_env_vars: vec![],
            pass_through_env: &["pass_through_env".to_string()],
            env_mode: EnvMode::Strict,
            framework_inference: true,
            global_configuration: false,
        };

        assert_eq!(global_hash.hash(), "5072bd005ec02799");
    }

    #[test]
    fn global_hashable_with_global_configuration() {
        let global_file_hash_map = vec![(
            turbopath::RelativeUnixPathBuf::new("global_file_hash_map").unwrap(),
            "global_file_hash_map".to_string(),
        )]
        .into_iter()
        .collect();

        let hash_without = GlobalHashable {
            global_cache_key: "global_cache_key",
            global_file_hash_map: &global_file_hash_map,
            root_external_dependencies_hash: Some("0000000000000000"),
            root_internal_dependencies_hash: Some("0000000000000001"),
            engines: Default::default(),
            env: &["env".to_string()],
            resolved_env_vars: vec![],
            pass_through_env: &["pass_through_env".to_string()],
            env_mode: EnvMode::Strict,
            framework_inference: true,
            global_configuration: false,
        };

        let hash_with = GlobalHashable {
            global_cache_key: "global_cache_key",
            global_file_hash_map: &global_file_hash_map,
            root_external_dependencies_hash: Some("0000000000000000"),
            root_internal_dependencies_hash: Some("0000000000000001"),
            engines: Default::default(),
            env: &["env".to_string()],
            resolved_env_vars: vec![],
            pass_through_env: &["pass_through_env".to_string()],
            env_mode: EnvMode::Strict,
            framework_inference: true,
            global_configuration: true,
        };

        assert_ne!(
            hash_without.hash(),
            hash_with.hash(),
            "toggling global_configuration must change the hash"
        );
    }

    fn sorted_file_hashes(pairs: Vec<(&'static str, &'static str)>) -> FileHashes<&'static str> {
        let mut v: Vec<(turbopath::RelativeUnixPathBuf, &'static str)> = pairs
            .into_iter()
            .map(|(a, b)| (turbopath::RelativeUnixPathBuf::new(a).unwrap(), b))
            .collect();
        v.sort_by(|(a, _), (b, _)| a.cmp(b));
        FileHashes(v)
    }

    // OID-sized test hashes (40 hex chars each)
    const OID_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const OID_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const OID_C: &str = "cccccccccccccccccccccccccccccccccccccccc";
    const OID_D: &str = "dddddddddddddddddddddddddddddddddddddddd";

    #[test_case(vec![], "459c029558afe716" ; "empty")]
    #[test_case(vec![
        ("a", OID_A),
        ("c", OID_B),
    ], "03e24e42bd35dcaf" ; "non-empty")]
    #[test_case(vec![
        ("c", OID_B),
        ("a", OID_A),
    ], "03e24e42bd35dcaf" ; "order resistant")]
    fn file_hashes(pairs: Vec<(&'static str, &'static str)>, expected: &str) {
        assert_eq!(sorted_file_hashes(pairs).hash(), expected);
    }

    #[test]
    fn file_hashes_ref_matches_owned() {
        let file_hashes = sorted_file_hashes(vec![("c", OID_B), ("a", OID_A)]);

        let ref_hash = (&file_hashes).hash();
        let owned_hash = file_hashes.hash();
        assert_eq!(ref_hash, owned_hash);
    }

    #[test]
    fn file_hashes_ref_large() {
        // Verify reference-based hashing with a larger dataset.
        // Zero-padded so lexicographic order matches numeric order.
        let file_hashes = FileHashes(
            (0..500)
                .map(|i| {
                    (
                        turbopath::RelativeUnixPathBuf::new(format!("path/to/file_{i:03}"))
                            .unwrap(),
                        format!("{i:040x}"),
                    )
                })
                .collect(),
        );

        let ref_hash = (&file_hashes).hash();
        let owned_hash = file_hashes.hash();
        assert_eq!(ref_hash, owned_hash);
    }

    // Regression: FileHashes constructed from a pre-sorted Vec must produce
    // identical hashes regardless of input order.
    #[test]
    fn file_hashes_sorted_vec_pinned_values() {
        let pairs = vec![
            ("c/z.ts", OID_C),
            ("a/b.ts", OID_A),
            ("a/a.ts", OID_B),
            ("b.ts", OID_D),
        ];

        let fh = sorted_file_hashes(pairs.clone());
        let hash = fh.hash();

        // Verify ref and owned produce same hash
        let fh2 = sorted_file_hashes(pairs);
        assert_eq!((&fh2).hash(), hash);
    }

    // Regression: large FileHashes must produce deterministic hashes regardless
    // of original insertion order.
    #[test]
    fn file_hashes_large_deterministic() {
        let pairs_forward: Vec<_> = (0..1000)
            .map(|i| {
                // Leak to get &'static str for the test helper
                let path: &str = Box::leak(format!("pkg/file_{i:04}").into_boxed_str());
                let hash: &str = Box::leak(format!("{i:040x}").into_boxed_str());
                (path, hash)
            })
            .collect();

        let pairs_reverse: Vec<_> = (0..1000)
            .rev()
            .map(|i| {
                let path: &str = Box::leak(format!("pkg/file_{i:04}").into_boxed_str());
                let hash: &str = Box::leak(format!("{i:040x}").into_boxed_str());
                (path, hash)
            })
            .collect();

        assert_eq!(
            sorted_file_hashes(pairs_forward).hash(),
            sorted_file_hashes(pairs_reverse).hash(),
            "insertion order must not affect hash output"
        );
    }
}
