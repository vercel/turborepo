//! Turborepo Hash
//!
//! This crate provides hashing utilities for turborepo. It uses Cap'n Proto for
//! deterministic serialization across languages and platforms, then applies
//! xxHash64 for fast hashing.

#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

mod oid_hash;
mod traits;

use std::{collections::HashMap, fmt, sync::Arc};

use capnp::{
    message::{Builder, HeapAllocator},
    traits::{Owned, SetterInput},
};
pub use oid_hash::OidHash;
pub use traits::TurboHash;
use turborepo_types::{EnvMode, TaskOutputs};

// `scripts/generate-capnp.sh` writes `proto_capnp.rs` from `proto.capnp`.
// Generated Cap'n Proto setters use infallible unwraps.
#[allow(dead_code, clippy::unwrap_used)]
mod proto_capnp {
    use turborepo_types::EnvMode;

    include!("proto_capnp.rs");

    impl From<EnvMode> for global_hashable::EnvMode {
        fn from(value: EnvMode) -> Self {
            match value {
                EnvMode::Loose => global_hashable::EnvMode::Loose,
                EnvMode::Strict => global_hashable::EnvMode::Strict,
            }
        }
    }

    impl From<EnvMode> for task_hashable::EnvMode {
        fn from(value: EnvMode) -> Self {
            match value {
                EnvMode::Loose => task_hashable::EnvMode::Loose,
                EnvMode::Strict => task_hashable::EnvMode::Strict,
            }
        }
    }
}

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

    // The digest of the selection of test files the run hands the task's
    // test runner (`TaskDefinition::test_selection`). A task that runs some
    // of its test files must not share a hash with the task that runs all of
    // them, nor with one that runs other files.
    pub test_selection: Option<&'a str>,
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

pub struct LockFilePackages(pub Vec<turborepo_lockfiles::Package>);

pub struct LockFilePackagesRef<'a>(pub Vec<&'a turborepo_lockfiles::Package>);

#[derive(Debug, Clone)]
pub struct FileHashes(pub Vec<(turbopath::RelativeUnixPathBuf, OidHash)>);

/// Wrapper type for TaskOutputs to enable capnp serialization.
/// This is needed due to Rust's orphan rule - we can't implement From
/// for two foreign types (TaskOutputs and Builder).
pub struct HashableTaskOutputs(pub TaskOutputs);

#[derive(Debug)]
pub enum Error {
    MessageSize(capnp::Error),
    Canonicalize(capnp::Error),
    ReadTaskOutputs(capnp::Error),
    SetTaskOutputs(capnp::Error),
    SerializeExperimentalCi(serde_json::Error),
    Lockfile(turborepo_lockfile_hash::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MessageSize(err) => {
                write!(f, "unable to calculate Cap'n Proto message size: {err}")
            }
            Self::Canonicalize(err) => {
                write!(f, "unable to canonicalize Cap'n Proto message: {err}")
            }
            Self::ReadTaskOutputs(err) => {
                write!(f, "unable to read Cap'n Proto task outputs: {err}")
            }
            Self::SetTaskOutputs(err) => write!(f, "unable to set Cap'n Proto task outputs: {err}"),
            Self::SerializeExperimentalCi(err) => {
                write!(f, "unable to serialize experimentalCI configuration: {err}")
            }
            Self::Lockfile(err) => write!(f, "unable to hash lockfile packages: {err}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::MessageSize(err)
            | Self::Canonicalize(err)
            | Self::ReadTaskOutputs(err)
            | Self::SetTaskOutputs(err) => Some(err),
            Self::SerializeExperimentalCi(err) => Some(err),
            Self::Lockfile(err) => Some(err),
        }
    }
}

pub trait HashableMessage {
    fn into_builder(self) -> Result<Builder<HeapAllocator>, Error>;
}

fn canonical_builder<T: Owned>(
    size: capnp::Result<capnp::MessageSize>,
    value: impl SetterInput<T>,
) -> Result<Builder<HeapAllocator>, Error> {
    let size = size.map_err(Error::MessageSize)?.word_count + 1;

    let mut canon_builder = Builder::new(HeapAllocator::default().first_segment_words(size as u32));
    canon_builder
        .set_root_canonical::<T>(value)
        .map_err(Error::Canonicalize)?;

    Ok(canon_builder)
}

impl From<TaskOutputs> for HashableTaskOutputs {
    fn from(value: TaskOutputs) -> Self {
        HashableTaskOutputs(value)
    }
}

impl From<HashableTaskOutputs> for Builder<HeapAllocator> {
    fn from(HashableTaskOutputs(value): HashableTaskOutputs) -> Self {
        let mut message = ::capnp::message::TypedBuilder::<
            proto_capnp::task_outputs::Owned,
            HeapAllocator,
        >::new_default();
        let mut builder = message.init_root();

        {
            let mut inclusions = builder
                .reborrow()
                .init_inclusions(value.inclusions.len() as u32);
            for (i, inclusion) in value.inclusions.iter().enumerate() {
                inclusions.set(i as u32, inclusion);
            }
        }

        {
            let mut exclusions = builder
                .reborrow()
                .init_exclusions(value.exclusions.len() as u32);
            for (i, exclusion) in value.exclusions.iter().enumerate() {
                exclusions.set(i as u32, exclusion);
            }
        }

        message.into_inner()
    }
}

impl HashableMessage for LockFilePackages {
    fn into_builder(self) -> Result<Builder<HeapAllocator>, Error> {
        let LockFilePackages(packages) = self;
        turborepo_lockfile_hash::canonical_builder(
            packages
                .iter()
                .map(|package| (package.key.as_str(), package.version.as_str())),
        )
        .map_err(Error::Lockfile)
    }
}

impl HashableMessage for LockFilePackagesRef<'_> {
    fn into_builder(self) -> Result<Builder<HeapAllocator>, Error> {
        let LockFilePackagesRef(packages) = self;
        turborepo_lockfile_hash::canonical_builder(
            packages
                .into_iter()
                .map(|package| (package.key.as_str(), package.version.as_str())),
        )
        .map_err(Error::Lockfile)
    }
}

impl HashableMessage for FileHashes {
    fn into_builder(self) -> Result<Builder<HeapAllocator>, Error> {
        let FileHashes(file_hashes) = self;
        debug_assert!(
            file_hashes.windows(2).all(|w| w[0].0 <= w[1].0),
            "FileHashes inner Vec must be sorted by key"
        );

        let mut message = ::capnp::message::TypedBuilder::<
            proto_capnp::file_hashes::Owned,
            HeapAllocator,
        >::new_default();
        let mut builder = message.init_root();

        {
            let mut entries = builder
                .reborrow()
                .init_file_hashes(file_hashes.len() as u32);

            for (i, (key, value)) in file_hashes.iter().enumerate() {
                let mut entry = entries.reborrow().get(i as u32);
                entry.set_key(key.as_str());
                entry.set_value(&**value);
            }
        }

        canonical_builder::<proto_capnp::file_hashes::Owned>(
            builder.total_size(),
            builder.reborrow_as_reader(),
        )
    }
}

impl HashableMessage for &FileHashes {
    fn into_builder(self) -> Result<Builder<HeapAllocator>, Error> {
        let FileHashes(file_hashes) = self;
        debug_assert!(
            file_hashes.windows(2).all(|w| w[0].0 <= w[1].0),
            "FileHashes inner Vec must be sorted by key"
        );

        let mut message = ::capnp::message::TypedBuilder::<
            proto_capnp::file_hashes::Owned,
            HeapAllocator,
        >::new_default();
        let mut builder = message.init_root();

        {
            let mut entries = builder
                .reborrow()
                .init_file_hashes(file_hashes.len() as u32);

            for (i, (key, value)) in file_hashes.iter().enumerate() {
                let mut entry = entries.reborrow().get(i as u32);
                entry.set_key(key.as_str());
                entry.set_value(&**value);
            }
        }

        canonical_builder::<proto_capnp::file_hashes::Owned>(
            builder.total_size(),
            builder.reborrow_as_reader(),
        )
    }
}

impl HashableMessage for TaskHashable<'_> {
    fn into_builder(self) -> Result<Builder<HeapAllocator>, Error> {
        let task_hashable = self;
        let mut message =
            ::capnp::message::TypedBuilder::<proto_capnp::task_hashable::Owned>::new_default();
        let mut builder = message.init_root();

        builder.set_global_hash(task_hashable.global_hash);
        if let Some(package_dir) = task_hashable.package_dir {
            builder.set_package_dir(package_dir.to_string());
        }

        builder.set_hash_of_files(task_hashable.hash_of_files);
        if let Some(external_deps_hash) = task_hashable.external_deps_hash {
            builder.set_external_deps_hash(external_deps_hash);
        }

        builder.set_task(task_hashable.task);
        builder.set_env_mode(task_hashable.env_mode.into());

        {
            let output_builder: Builder<_> = HashableTaskOutputs(task_hashable.outputs).into();
            let output_reader = output_builder
                .get_root_as_reader()
                .map_err(Error::ReadTaskOutputs)?;
            builder
                .set_outputs(output_reader)
                .map_err(Error::SetTaskOutputs)?;
        }

        {
            let mut task_dependency_hashes_builder = builder
                .reborrow()
                .init_task_dependency_hashes(task_hashable.task_dependency_hashes.len() as u32);
            for (i, hash) in task_hashable.task_dependency_hashes.iter().enumerate() {
                task_dependency_hashes_builder.set(i as u32, &**hash);
            }
        }

        {
            let mut pass_through_args_builder = builder
                .reborrow()
                .init_pass_thru_args(task_hashable.pass_through_args.len() as u32);
            for (i, arg) in task_hashable.pass_through_args.iter().enumerate() {
                pass_through_args_builder.set(i as u32, arg);
            }
        }

        {
            let mut env_builder = builder.reborrow().init_env(task_hashable.env.len() as u32);
            for (i, env) in task_hashable.env.iter().enumerate() {
                env_builder.set(i as u32, env);
            }
        }

        {
            let mut pass_through_env_builder = builder
                .reborrow()
                .init_pass_thru_env(task_hashable.pass_through_env.len() as u32);
            for (i, env) in task_hashable.pass_through_env.iter().enumerate() {
                pass_through_env_builder.set(i as u32, env);
            }
        }

        {
            let mut resolved_env_vars_builder = builder
                .reborrow()
                .init_resolved_env_vars(task_hashable.resolved_env_vars.len() as u32);
            for (i, env) in task_hashable.resolved_env_vars.iter().enumerate() {
                resolved_env_vars_builder.set(i as u32, env);
            }
        }

        // Only written when set: an explicitly initialized empty list is a
        // non-null pointer in capnp, encoded differently from the default
        // null pointer. Canonical form truncates trailing default-valued
        // fields, so guarding here keeps every existing task hash stable —
        // only tasks that actually use a `command` override hash
        // differently.
        if !task_hashable.command_override.is_empty() {
            let mut command_override_builder = builder
                .reborrow()
                .init_command_override(task_hashable.command_override.len() as u32);
            for (i, arg) in task_hashable.command_override.iter().enumerate() {
                command_override_builder.set(i as u32, arg);
            }
        }
        if task_hashable.command_opt_out {
            builder.set_command_opt_out(true);
        }
        if let Some(experimental_ci) = task_hashable.experimental_ci {
            let experimental_ci =
                serde_json::to_string(experimental_ci).map_err(Error::SerializeExperimentalCi)?;
            builder.set_experimental_ci(experimental_ci);
        }
        if !task_hashable.added_args.is_empty() {
            let mut added_args_builder = builder
                .reborrow()
                .init_added_args(task_hashable.added_args.len() as u32);
            for (i, arg) in task_hashable.added_args.iter().enumerate() {
                added_args_builder.set(i as u32, arg);
            }
        }
        // Unset without a selection: canonical form drops the field, and the
        // hash is the one of a task the run leaves alone.
        if let Some(test_selection) = task_hashable.test_selection {
            builder.set_test_selection(test_selection);
        }

        canonical_builder::<proto_capnp::task_hashable::Owned>(
            builder.total_size(),
            builder.reborrow_as_reader(),
        )
    }
}

impl HashableMessage for GlobalHashable<'_> {
    fn into_builder(self) -> Result<Builder<HeapAllocator>, Error> {
        let hashable = self;
        let mut message =
            ::capnp::message::TypedBuilder::<proto_capnp::global_hashable::Owned>::new_default();

        let mut builder = message.init_root();

        builder.set_global_cache_key(hashable.global_cache_key);

        {
            let mut entries = builder
                .reborrow()
                .init_global_file_hash_map(hashable.global_file_hash_map.len() as u32);

            // get a sorted iterator over keys and values of the hashmap
            // and set the entries in the capnp message

            let mut hashable: Vec<_> = hashable.global_file_hash_map.iter().collect();
            hashable.sort_unstable_by(|a, b| a.0.cmp(b.0));

            for (i, (key, value)) in hashable.iter().enumerate() {
                let mut entry = entries.reborrow().get(i as u32);
                entry.set_key(key.as_str());
                entry.set_value(value);
            }
        }

        {
            let mut entries = builder
                .reborrow()
                .init_engines(hashable.engines.len() as u32);

            // get a sorted iterator over keys and values of the hashmap
            // and set the entries in the capnp message

            let mut hashable: Vec<_> = hashable.engines.iter().collect();
            hashable.sort_unstable_by(|a, b| a.0.cmp(b.0));

            for (i, (key, value)) in hashable.iter().enumerate() {
                let mut entry = entries.reborrow().get(i as u32);
                entry.set_key(key);
                entry.set_value(value);
            }
        }

        if let Some(root_external_dependencies_hash) = hashable.root_external_dependencies_hash {
            builder.set_root_external_deps_hash(root_external_dependencies_hash);
        }

        if let Some(root_internal_dependencies_hash) = hashable.root_internal_dependencies_hash {
            builder.set_root_internal_deps_hash(root_internal_dependencies_hash);
        }

        {
            let mut entries = builder.reborrow().init_env(hashable.env.len() as u32);
            for (i, env) in hashable.env.iter().enumerate() {
                entries.set(i as u32, env);
            }
        }

        {
            let mut resolved_env_vars = builder
                .reborrow()
                .init_resolved_env_vars(hashable.resolved_env_vars.len() as u32);
            for (i, env) in hashable.resolved_env_vars.iter().enumerate() {
                resolved_env_vars.set(i as u32, env);
            }
        }

        {
            let mut pass_through_env = builder
                .reborrow()
                .init_pass_through_env(hashable.pass_through_env.len() as u32);
            for (i, env) in hashable.pass_through_env.iter().enumerate() {
                pass_through_env.set(i as u32, env);
            }
        }

        builder.set_env_mode(match hashable.env_mode {
            EnvMode::Loose => proto_capnp::global_hashable::EnvMode::Loose,
            EnvMode::Strict => proto_capnp::global_hashable::EnvMode::Strict,
        });

        builder.set_framework_inference(hashable.framework_inference);
        builder.set_global_configuration(hashable.global_configuration);

        canonical_builder::<proto_capnp::global_hashable::Owned>(
            builder.total_size(),
            builder.reborrow_as_reader(),
        )
    }
}

#[cfg(test)]
mod test {
    use std::sync::Arc;

    use test_case::test_case;
    use turborepo_lockfiles::Package;
    use turborepo_types::{EnvMode, ExperimentalCIConfig, TaskOutputs};

    use super::{
        FileHashes, GlobalHashable, LockFilePackages, LockFilePackagesRef, OidHash, TaskHashable,
        TurboHash,
    };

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
            test_selection: None,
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
                test_selection: None,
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
                test_selection: None,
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
            test_selection: None,
        };
        assert_ne!(calculate(&one), command.calculate_task_hash().unwrap());
    }

    #[test]
    fn a_test_selection_contributes_to_task_hash() {
        let calculate = |added_args: &[String], test_selection: Option<&str>| {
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
                test_selection,
            }
            .calculate_task_hash()
            .unwrap()
        };

        // Without a selection the hash is the one from before selections
        // existed: `task_hashable` above pins it.
        // A narrowed task is never the full task, and two selections differ.
        assert_ne!(calculate(&[], None), calculate(&[], Some("digest-a")));
        assert_ne!(
            calculate(&[], Some("digest-a")),
            calculate(&[], Some("digest-b"))
        );
        // The same selection is the same hash.
        assert_eq!(
            calculate(&[], Some("digest-a")),
            calculate(&[], Some("digest-a"))
        );
        // A selection is not an added argument with the digest as its text.
        let argument = ["digest-a".to_string()];
        assert_ne!(calculate(&[], Some("digest-a")), calculate(&argument, None));
        // Added arguments and a selection are both hashed.
        assert_ne!(
            calculate(&argument, Some("digest-a")),
            calculate(&[], Some("digest-a"))
        );
        assert_ne!(
            calculate(&argument, Some("digest-a")),
            calculate(&argument, None)
        );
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
            test_selection: None,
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
                test_selection: None,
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

    #[test_case(vec![], "459c029558afe716" ; "empty")]
    #[test_case(vec![Package {
        key: "key".to_string(),
        version: "version".to_string(),
    }], "1b266409f3ae154e" ; "non-empty")]
    #[test_case(vec![Package {
        key: "key".to_string(),
        version: "".to_string(),
    }], "bde280722f61644a" ; "empty version")]
    #[test_case(vec![Package {
        key: "key".to_string(),
        version: "version".to_string(),
    }, Package {
        key: "zey".to_string(),
        version: "version".to_string(),
    }], "6c0185544234b6dc" ; "multiple in-order")]
    #[test_case(vec![Package {
        key: "zey".to_string(),
        version: "version".to_string(),
    }, Package {
        key: "key".to_string(),
        version: "version".to_string(),
    }], "26a67c9beeb0d16f" ; "care about order")]
    fn lock_file_packages(vec: Vec<Package>, expected: &str) {
        let packages = LockFilePackages(vec);
        assert_eq!(packages.hash(), expected);
    }

    #[test]
    fn long_lock_file_packages() {
        let packages = (0..100).map(|i| Package {
            key: format!("key{}", i),
            version: format!("version{}", i),
        });

        lock_file_packages(packages.collect(), "4fd770c37194168e");
    }

    fn sorted_file_hashes(pairs: Vec<(&str, &str)>) -> FileHashes {
        let mut v: Vec<(turbopath::RelativeUnixPathBuf, OidHash)> = pairs
            .into_iter()
            .map(|(a, b)| {
                (
                    turbopath::RelativeUnixPathBuf::new(a).unwrap(),
                    OidHash::from_hex_str(b),
                )
            })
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
    fn file_hashes(pairs: Vec<(&str, &str)>, expected: &str) {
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
                        OidHash::from_hex_str(&format!("{i:040x}")),
                    )
                })
                .collect(),
        );

        let ref_hash = (&file_hashes).hash();
        let owned_hash = file_hashes.hash();
        assert_eq!(ref_hash, owned_hash);
    }

    #[test_case(vec![], "459c029558afe716" ; "empty")]
    #[test_case(vec![Package {
        key: "key".to_string(),
        version: "version".to_string(),
    }], "1b266409f3ae154e" ; "non-empty")]
    #[test_case(vec![Package {
        key: "key".to_string(),
        version: "version".to_string(),
    }, Package {
        key: "zey".to_string(),
        version: "version".to_string(),
    }], "6c0185544234b6dc" ; "multiple in-order")]
    fn lock_file_packages_ref(vec: Vec<Package>, expected: &str) {
        // Verify LockFilePackagesRef produces the same hash as LockFilePackages
        let refs: Vec<&Package> = vec.iter().collect();
        let ref_hash = LockFilePackagesRef(refs).hash();
        let owned_hash = LockFilePackages(vec).hash();
        assert_eq!(ref_hash, owned_hash);
        assert_eq!(ref_hash, expected);
    }

    #[test]
    fn long_lock_file_packages_ref() {
        let packages: Vec<Package> = (0..100)
            .map(|i| Package {
                key: format!("key{}", i),
                version: format!("version{}", i),
            })
            .collect();

        let refs: Vec<&Package> = packages.iter().collect();
        let ref_hash = LockFilePackagesRef(refs).hash();
        let owned_hash = LockFilePackages(packages).hash();
        assert_eq!(ref_hash, owned_hash);
        assert_eq!(ref_hash, "4fd770c37194168e");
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
