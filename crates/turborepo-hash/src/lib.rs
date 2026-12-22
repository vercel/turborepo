//! Turborepo Hash
//!
//! This crate provides hashing utilities for turborepo. It uses Cap'n Proto for
//! deterministic serialization across languages and platforms, then applies
//! xxHash64 for fast hashing.

#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

mod traits;

use std::{cell::RefCell, collections::HashMap, fmt, sync::Arc};

use capnp::{
    message::{Builder, HeapAllocator, ScratchSpaceHeapAllocator, SingleSegmentAllocator},
    traits::{Owned, SetterInput},
};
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
        }
    }
}

pub trait HashableMessage {
    fn into_builder(self) -> Result<Builder<HeapAllocator>, Error>;

    fn try_hash_u64(self) -> Result<u64, Error>
    where
        Self: Sized,
    {
        let message = self.into_builder()?;
        Ok(hash_canonical_builder(&message))
    }
}

fn hash_canonical_builder(message: &Builder<HeapAllocator>) -> u64 {
    let segments = message.get_segments_for_output();
    debug_assert_eq!(segments.len(), 1, "message is not canonical");
    xxhash_rust::xxh64::xxh64(segments[0], 0)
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

impl<T: AsRef<str>> HashableMessage for FileHashes<T> {
    fn into_builder(self) -> Result<Builder<HeapAllocator>, Error> {
        let FileHashes(file_hashes) = self;
        file_hashes_builder(&file_hashes)
    }

    fn try_hash_u64(self) -> Result<u64, Error> {
        let FileHashes(file_hashes) = self;
        hash_file_hashes_canonical(&file_hashes)
    }
}

impl<T: AsRef<str>> HashableMessage for &FileHashes<T> {
    fn into_builder(self) -> Result<Builder<HeapAllocator>, Error> {
        let FileHashes(file_hashes) = self;
        file_hashes_builder(file_hashes)
    }

    fn try_hash_u64(self) -> Result<u64, Error> {
        let FileHashes(file_hashes) = self;
        hash_file_hashes_canonical(file_hashes)
    }
}

// Canonical Cap'n Proto xxHash64 of an empty `proto_capnp::FileHashes` message
// (`init_file_hashes(0)`). Verified against `file_hashes_builder(&[])` in
// tests.
const EMPTY_FILE_HASHES_XXH64: u64 = 0x459c_0295_58af_e716;

// Cap'n Proto encodes pointer offsets as signed 30-bit integers and list
// element/word counts as unsigned 29-bit integers.
const MAX_CAPNP_POINTER_OFFSET: u64 = (1 << 29) - 1;
const MAX_CAPNP_LIST_COUNT: u64 = (1 << 29) - 1;
const WORD_BUF_LEN: usize = 512;
const ZERO_PAD: [u8; 8] = [0u8; 8];

/// Stack-buffered xxHash64 feeder that batches 8-byte words and padded text
/// payloads into 512-byte (16 xxh64 stripes) chunks with zero heap allocations.
struct StreamingXxh64 {
    hasher: xxhash_rust::xxh64::Xxh64,
    buf: [u8; WORD_BUF_LEN],
    pos: usize,
}

impl StreamingXxh64 {
    #[inline]
    fn new() -> Self {
        Self {
            hasher: xxhash_rust::xxh64::Xxh64::new(0),
            buf: [0u8; WORD_BUF_LEN],
            pos: 0,
        }
    }

    #[inline]
    fn push_word(&mut self, word: u64) {
        if self.pos > WORD_BUF_LEN - 8 {
            self.hasher.update(&self.buf[..self.pos]);
            self.pos = 0;
        }
        self.buf[self.pos..self.pos + 8].copy_from_slice(&word.to_le_bytes());
        self.pos += 8;
    }

    #[inline]
    fn push_padded_text(&mut self, bytes: &[u8]) {
        let pad = 8 - (bytes.len() & 7);
        let total = bytes.len() + pad;
        if total <= WORD_BUF_LEN {
            if self.pos + total > WORD_BUF_LEN {
                self.hasher.update(&self.buf[..self.pos]);
                self.pos = 0;
            }
            let mid = self.pos + bytes.len();
            self.buf[self.pos..mid].copy_from_slice(bytes);
            self.buf[mid..self.pos + total].fill(0);
            self.pos += total;
        } else {
            if self.pos > 0 {
                self.hasher.update(&self.buf[..self.pos]);
                self.pos = 0;
            }
            self.hasher.update(bytes);
            self.hasher.update(&ZERO_PAD[..pad]);
        }
    }

    #[inline]
    fn finish(mut self) -> u64 {
        if self.pos > 0 {
            self.hasher.update(&self.buf[..self.pos]);
        }
        self.hasher.digest()
    }
}

fn hash_file_hashes_canonical<T: AsRef<str>>(
    file_hashes: &[(turbopath::RelativeUnixPathBuf, T)],
) -> Result<u64, Error> {
    debug_assert!(
        file_hashes.windows(2).all(|w| w[0].0 <= w[1].0),
        "FileHashes inner Vec must be sorted by key"
    );

    if file_hashes.is_empty() {
        return Ok(EMPTY_FILE_HASHES_XXH64);
    }

    let n = file_hashes.len() as u64;
    let Some(list_words) = n.checked_mul(2) else {
        return Ok(hash_canonical_builder(&file_hashes_builder(file_hashes)?));
    };
    if list_words > MAX_CAPNP_LIST_COUNT {
        return Ok(hash_canonical_builder(&file_hashes_builder(file_hashes)?));
    }

    let mut stream = StreamingXxh64::new();

    // Word 0: root struct pointer (type=0, offset=0, data=0, ptrs=1).
    stream.push_word(1u64 << 48);
    // Word 1: `fileHashes` composite list pointer (type=1, offset=0, elem_size=7,
    // word_count=2*n).
    stream.push_word(1u64 | (7u64 << 32) | (list_words << 35));
    // Word 2: composite list tag (type=0, elem_count=n, data=0, ptrs=2).
    stream.push_word((n << 2) | (2u64 << 48));

    // Pass 1: Entry pointer table (2 words per entry: key @0, value @1).
    let mut text_cursor = list_words;
    for (i, (key, value)) in file_hashes.iter().enumerate() {
        let base = (i as u64) * 2;

        let Some(key_len) = (key.as_str().len() as u64)
            .checked_add(1)
            .filter(|&len| len <= MAX_CAPNP_LIST_COUNT)
        else {
            return Ok(hash_canonical_builder(&file_hashes_builder(file_hashes)?));
        };
        let key_off = text_cursor - (base + 1);
        if key_off > MAX_CAPNP_POINTER_OFFSET {
            return Ok(hash_canonical_builder(&file_hashes_builder(file_hashes)?));
        }
        stream.push_word(1u64 | (key_off << 2) | (2u64 << 32) | (key_len << 35));
        let Some(next_cursor) = text_cursor.checked_add(key_len.div_ceil(8)) else {
            return Ok(hash_canonical_builder(&file_hashes_builder(file_hashes)?));
        };
        text_cursor = next_cursor;

        let Some(val_len) = (value.as_ref().len() as u64)
            .checked_add(1)
            .filter(|&len| len <= MAX_CAPNP_LIST_COUNT)
        else {
            return Ok(hash_canonical_builder(&file_hashes_builder(file_hashes)?));
        };
        let val_off = text_cursor - (base + 2);
        if val_off > MAX_CAPNP_POINTER_OFFSET {
            return Ok(hash_canonical_builder(&file_hashes_builder(file_hashes)?));
        }
        stream.push_word(1u64 | (val_off << 2) | (2u64 << 32) | (val_len << 35));
        let Some(next_cursor) = text_cursor.checked_add(val_len.div_ceil(8)) else {
            return Ok(hash_canonical_builder(&file_hashes_builder(file_hashes)?));
        };
        text_cursor = next_cursor;
    }

    // Ensure the full canonical message also fits within Cap'n Proto's
    // single-segment limit.
    if text_cursor > MAX_CAPNP_POINTER_OFFSET - 3 {
        return Ok(hash_canonical_builder(&file_hashes_builder(file_hashes)?));
    }

    // Pass 2: NUL-terminated, 8-byte-padded text payloads in entry order,
    // continuing directly in the same stack buffer without a mid-stream flush.
    for (key, value) in file_hashes {
        stream.push_padded_text(key.as_str().as_bytes());
        stream.push_padded_text(value.as_ref().as_bytes());
    }

    Ok(stream.finish())
}

fn file_hashes_builder<T: AsRef<str>>(
    file_hashes: &[(turbopath::RelativeUnixPathBuf, T)],
) -> Result<Builder<HeapAllocator>, Error> {
    debug_assert!(
        file_hashes.windows(2).all(|w| w[0].0 <= w[1].0),
        "FileHashes inner Vec must be sorted by key"
    );

    let estimated_words: usize = file_hashes
        .iter()
        .map(|(key, value)| {
            2 + (key.as_str().len() + 1).div_ceil(8) + (value.as_ref().len() + 1).div_ceil(8)
        })
        .fold(3usize, usize::saturating_add);
    let allocator = match u32::try_from(estimated_words) {
        Ok(words) => HeapAllocator::default().first_segment_words(words),
        Err(_) => HeapAllocator::default(),
    };
    let mut message = ::capnp::message::TypedBuilder::<
        proto_capnp::file_hashes::Owned,
        HeapAllocator,
    >::new(Builder::new(allocator));
    let mut builder = message.init_root();

    {
        let mut entries = builder
            .reborrow()
            .init_file_hashes(file_hashes.len() as u32);

        for (i, (key, value)) in file_hashes.iter().enumerate() {
            let mut entry = entries.reborrow().get(i as u32);
            entry.set_key(key.as_str());
            entry.set_value(value.as_ref());
        }
    }

    canonical_builder::<proto_capnp::file_hashes::Owned>(
        builder.total_size(),
        builder.reborrow_as_reader(),
    )
}

// Maximum per-buffer word capacity (8192 words = 64 KiB) retained in
// thread-local scratch storage for schema-driven Cap'n Proto hashing.
const MAX_SCRATCH_WORDS: usize = 8192;

thread_local! {
    static SCRATCH_BUFFERS: RefCell<(Vec<capnp::Word>, Vec<capnp::Word>)> =
        const { RefCell::new((Vec::new(), Vec::new())) };
}

#[inline]
fn text_words(s: &str) -> usize {
    (s.len() + 1).div_ceil(8)
}

#[inline]
fn text_list_words<S: AsRef<str>>(items: &[S]) -> usize {
    items
        .iter()
        .map(|s| 1usize.saturating_add(text_words(s.as_ref())))
        .fold(0usize, usize::saturating_add)
}

fn heap_allocator_for_words(words: usize) -> HeapAllocator {
    const MAX_FIRST_SEGMENT_WORDS: usize = 1 << 29;
    if (1..=MAX_FIRST_SEGMENT_WORDS).contains(&words) {
        HeapAllocator::default().first_segment_words(words as u32)
    } else {
        HeapAllocator::default()
    }
}

fn canonicalize_to_heap<T, A>(
    message: &::capnp::message::TypedBuilder<T, A>,
    source_words: usize,
) -> Result<u64, Error>
where
    T: Owned,
    A: capnp::message::Allocator,
    for<'a> T::Reader<'a>: SetterInput<T>,
{
    const MAX_FIRST_SEGMENT_WORDS: usize = 1 << 29;
    let reader = message.get_root_as_reader().map_err(Error::Canonicalize)?;
    if (1..=MAX_FIRST_SEGMENT_WORDS).contains(&source_words) {
        let mut canon =
            Builder::new(HeapAllocator::default().first_segment_words(source_words as u32));
        canon
            .set_root_canonical::<T>(reader)
            .map_err(Error::Canonicalize)?;
        Ok(hash_canonical_builder(&canon))
    } else {
        let size = message
            .borrow_inner()
            .get_root_as_reader::<capnp::any_pointer::Reader<'_>>()
            .and_then(|root| root.target_size());
        let canon = canonical_builder::<T>(size, reader)?;
        Ok(hash_canonical_builder(&canon))
    }
}

fn hash_with_heap<T>(
    estimated_words: usize,
    populate: impl FnOnce(T::Builder<'_>) -> Result<(), Error>,
) -> Result<u64, Error>
where
    T: Owned,
    for<'a> T::Reader<'a>: SetterInput<T>,
{
    let mut message = ::capnp::message::TypedBuilder::<T, HeapAllocator>::new(Builder::new(
        heap_allocator_for_words(estimated_words),
    ));
    populate(message.init_root())?;

    let source_words = message.borrow_inner().size_in_words();
    canonicalize_to_heap(&message, source_words)
}

fn hash_with_scratch<T>(
    estimated_words: usize,
    populate: impl FnOnce(T::Builder<'_>) -> Result<(), Error>,
) -> Result<u64, Error>
where
    T: Owned,
    for<'a> T::Reader<'a>: SetterInput<T>,
{
    if estimated_words > MAX_SCRATCH_WORDS {
        return hash_with_heap::<T>(estimated_words, populate);
    }

    let mut populate = Some(populate);
    if let Ok(Some(result)) = SCRATCH_BUFFERS.try_with(|cell| {
        let Ok(mut buffers) = cell.try_borrow_mut() else {
            return None;
        };
        let populate = populate.take()?;
        let (build_buf, canon_buf) = &mut *buffers;

        let build_words = estimated_words.clamp(64, MAX_SCRATCH_WORDS);
        if build_buf.len() < build_words {
            build_buf.resize(build_words, capnp::word(0, 0, 0, 0, 0, 0, 0, 0));
        }

        let build_alloc = ScratchSpaceHeapAllocator::new(capnp::Word::words_to_bytes_mut(
            &mut build_buf[..build_words],
        ));
        let mut message = ::capnp::message::TypedBuilder::<T, ScratchSpaceHeapAllocator<'_>>::new(
            Builder::new(build_alloc),
        );
        if let Err(err) = populate(message.init_root()) {
            return Some(Err(err));
        }

        let source_words = message.borrow_inner().size_in_words();
        let canon_words = source_words.max(1);
        if canon_words <= MAX_SCRATCH_WORDS {
            let reader = match message.get_root_as_reader() {
                Ok(reader) => reader,
                Err(err) => return Some(Err(Error::Canonicalize(err))),
            };
            if canon_buf.len() < canon_words {
                canon_buf.resize(canon_words, capnp::word(0, 0, 0, 0, 0, 0, 0, 0));
            }
            let canon_alloc = SingleSegmentAllocator::new(capnp::Word::words_to_bytes_mut(
                &mut canon_buf[..canon_words],
            ));
            let mut canon = Builder::new(canon_alloc);
            if let Err(err) = canon.set_root_canonical::<T>(reader) {
                return Some(Err(Error::Canonicalize(err)));
            }
            let segments = canon.get_segments_for_output();
            debug_assert_eq!(segments.len(), 1, "message is not canonical");
            Some(Ok(xxhash_rust::xxh64::xxh64(segments[0], 0)))
        } else {
            Some(canonicalize_to_heap(&message, source_words))
        }
    }) {
        return result;
    }

    if let Some(populate) = populate {
        hash_with_heap::<T>(estimated_words, populate)
    } else {
        unreachable!("populate is only taken when scratch path returns Some")
    }
}

fn estimate_task_hashable_words(task_hashable: &TaskHashable<'_>) -> usize {
    let mut words = 32usize;
    words = words.saturating_add(text_words(task_hashable.global_hash));
    if let Some(package_dir) = &task_hashable.package_dir {
        words = words.saturating_add(text_words(package_dir.as_str()));
    }
    words = words.saturating_add(text_words(task_hashable.hash_of_files));
    if let Some(external_deps_hash) = task_hashable.external_deps_hash {
        words = words.saturating_add(text_words(external_deps_hash));
    }
    words = words.saturating_add(text_words(task_hashable.task));
    words = words.saturating_add(text_list_words(&task_hashable.outputs.inclusions));
    words = words.saturating_add(text_list_words(&task_hashable.outputs.exclusions));
    words = words.saturating_add(text_list_words(&task_hashable.task_dependency_hashes));
    words = words.saturating_add(text_list_words(task_hashable.pass_through_args));
    words = words.saturating_add(text_list_words(task_hashable.env));
    words = words.saturating_add(text_list_words(&task_hashable.resolved_env_vars));
    words = words.saturating_add(text_list_words(task_hashable.pass_through_env));
    words = words.saturating_add(text_list_words(task_hashable.command_override));
    if task_hashable.experimental_ci.is_some() {
        words = words.saturating_add(16);
    }
    words = words.saturating_add(text_list_words(task_hashable.added_args));
    words
}

fn populate_task_hashable(
    task_hashable: TaskHashable<'_>,
    mut builder: proto_capnp::task_hashable::Builder<'_>,
) -> Result<(), Error> {
    builder.set_global_hash(task_hashable.global_hash);
    if let Some(package_dir) = task_hashable.package_dir {
        builder.set_package_dir(package_dir.as_str());
    }

    builder.set_hash_of_files(task_hashable.hash_of_files);
    if let Some(external_deps_hash) = task_hashable.external_deps_hash {
        builder.set_external_deps_hash(external_deps_hash);
    }

    builder.set_task(task_hashable.task);
    builder.set_env_mode(task_hashable.env_mode.into());

    {
        let mut outputs = builder.reborrow().init_outputs();
        {
            let mut inclusions = outputs
                .reborrow()
                .init_inclusions(task_hashable.outputs.inclusions.len() as u32);
            for (i, inclusion) in task_hashable.outputs.inclusions.iter().enumerate() {
                inclusions.set(i as u32, inclusion);
            }
        }
        {
            let mut exclusions = outputs
                .reborrow()
                .init_exclusions(task_hashable.outputs.exclusions.len() as u32);
            for (i, exclusion) in task_hashable.outputs.exclusions.iter().enumerate() {
                exclusions.set(i as u32, exclusion);
            }
        }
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

    Ok(())
}

impl HashableMessage for TaskHashable<'_> {
    fn into_builder(self) -> Result<Builder<HeapAllocator>, Error> {
        let mut message = ::capnp::message::TypedBuilder::<
            proto_capnp::task_hashable::Owned,
            HeapAllocator,
        >::new(Builder::new(heap_allocator_for_words(
            estimate_task_hashable_words(&self),
        )));
        let mut builder = message.init_root();
        populate_task_hashable(self, builder.reborrow())?;

        canonical_builder::<proto_capnp::task_hashable::Owned>(
            builder.total_size(),
            builder.reborrow_as_reader(),
        )
    }

    fn try_hash_u64(self) -> Result<u64, Error> {
        let estimated_words = estimate_task_hashable_words(&self);
        hash_with_scratch::<proto_capnp::task_hashable::Owned>(estimated_words, move |builder| {
            populate_task_hashable(self, builder)
        })
    }
}

fn estimate_global_hashable_words(hashable: &GlobalHashable<'_>) -> usize {
    let mut words = 24usize;
    words = words.saturating_add(text_words(hashable.global_cache_key));
    for (key, value) in hashable.global_file_hash_map {
        words = words
            .saturating_add(2)
            .saturating_add(text_words(key.as_str()))
            .saturating_add(text_words(value));
    }
    for (key, value) in &hashable.engines {
        words = words
            .saturating_add(2)
            .saturating_add(text_words(key))
            .saturating_add(text_words(value));
    }
    if let Some(root_external_dependencies_hash) = hashable.root_external_dependencies_hash {
        words = words.saturating_add(text_words(root_external_dependencies_hash));
    }
    if let Some(root_internal_dependencies_hash) = hashable.root_internal_dependencies_hash {
        words = words.saturating_add(text_words(root_internal_dependencies_hash));
    }
    words = words.saturating_add(text_list_words(hashable.env));
    words = words.saturating_add(text_list_words(&hashable.resolved_env_vars));
    words = words.saturating_add(text_list_words(hashable.pass_through_env));
    words
}

fn populate_global_hashable(
    hashable: GlobalHashable<'_>,
    mut builder: proto_capnp::global_hashable::Builder<'_>,
) {
    builder.set_global_cache_key(hashable.global_cache_key);

    {
        let mut entries = builder
            .reborrow()
            .init_global_file_hash_map(hashable.global_file_hash_map.len() as u32);

        if hashable.global_file_hash_map.len() == 1 {
            if let Some((key, value)) = hashable.global_file_hash_map.iter().next() {
                let mut entry = entries.reborrow().get(0);
                entry.set_key(key.as_str());
                entry.set_value(value);
            }
        } else if !hashable.global_file_hash_map.is_empty() {
            // get a sorted iterator over keys and values of the hashmap
            // and set the entries in the capnp message
            let mut sorted: Vec<_> = hashable.global_file_hash_map.iter().collect();
            sorted.sort_unstable_by(|a, b| a.0.cmp(b.0));

            for (i, (key, value)) in sorted.iter().enumerate() {
                let mut entry = entries.reborrow().get(i as u32);
                entry.set_key(key.as_str());
                entry.set_value(value);
            }
        }
    }

    {
        let mut entries = builder
            .reborrow()
            .init_engines(hashable.engines.len() as u32);

        if hashable.engines.len() == 1 {
            if let Some((key, value)) = hashable.engines.iter().next() {
                let mut entry = entries.reborrow().get(0);
                entry.set_key(key);
                entry.set_value(value);
            }
        } else if !hashable.engines.is_empty() {
            // get a sorted iterator over keys and values of the hashmap
            // and set the entries in the capnp message
            let mut sorted: Vec<_> = hashable.engines.iter().collect();
            sorted.sort_unstable_by(|a, b| a.0.cmp(b.0));

            for (i, (key, value)) in sorted.iter().enumerate() {
                let mut entry = entries.reborrow().get(i as u32);
                entry.set_key(key);
                entry.set_value(value);
            }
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
}

impl HashableMessage for GlobalHashable<'_> {
    fn into_builder(self) -> Result<Builder<HeapAllocator>, Error> {
        let mut message = ::capnp::message::TypedBuilder::<
            proto_capnp::global_hashable::Owned,
            HeapAllocator,
        >::new(Builder::new(heap_allocator_for_words(
            estimate_global_hashable_words(&self),
        )));
        let mut builder = message.init_root();
        populate_global_hashable(self, builder.reborrow());

        canonical_builder::<proto_capnp::global_hashable::Owned>(
            builder.total_size(),
            builder.reborrow_as_reader(),
        )
    }

    fn try_hash_u64(self) -> Result<u64, Error> {
        let estimated_words = estimate_global_hashable_words(&self);
        hash_with_scratch::<proto_capnp::global_hashable::Owned>(estimated_words, move |builder| {
            populate_global_hashable(self, builder);
            Ok(())
        })
    }
}

#[cfg(test)]
mod test {
    use std::{collections::HashMap, sync::Arc};

    use test_case::test_case;
    use turborepo_types::{EnvMode, ExperimentalCIConfig, TaskOutputs};

    use super::{
        FileHashes, GlobalHashable, HashableMessage, MAX_SCRATCH_WORDS, TaskHashable, TurboHash,
        estimate_global_hashable_words, estimate_task_hashable_words,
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

    fn assert_file_hashes_matches_capnp<T: AsRef<str> + Clone>(file_hashes: &FileHashes<T>) {
        let builder = file_hashes.into_builder().unwrap();
        let segments = builder.get_segments_for_output();
        assert_eq!(segments.len(), 1, "capnp builder output must be canonical");
        let expected = xxhash_rust::xxh64::xxh64(segments[0], 0);

        assert_eq!(file_hashes.try_hash_u64().unwrap(), expected);
        assert_eq!(
            FileHashes::clone(file_hashes).try_hash_u64().unwrap(),
            expected
        );
        assert_eq!(file_hashes.hash(), hex::encode(expected.to_be_bytes()));
    }

    #[test]
    fn file_hashes_streaming_matches_capnp_builder() {
        // Empty
        assert_file_hashes_matches_capnp(&FileHashes::<String>(vec![]));

        // Single entry
        assert_file_hashes_matches_capnp(&sorted_file_hashes(vec![("index.ts", OID_A)]));

        // Empty values and empty key
        assert_file_hashes_matches_capnp(&sorted_file_hashes(vec![("empty.txt", "")]));
        assert_file_hashes_matches_capnp(&sorted_file_hashes(vec![("", "")]));
        assert_file_hashes_matches_capnp(&sorted_file_hashes(vec![
            ("a.txt", ""),
            ("b.txt", OID_A),
            ("c.txt", ""),
        ]));

        // Unicode paths and values
        assert_file_hashes_matches_capnp(&sorted_file_hashes(vec![
            ("src/日本語/ファイル.ts", "ハッシュ値"),
            ("docs/café.md", OID_B),
            ("assets/🚀-icon.svg", OID_C),
            ("a/Ω.txt", ""),
        ]));

        // All string lengths 0..=64 across key and value alignment boundaries
        for len in 0..=64 {
            let key = turbopath::RelativeUnixPathBuf::new("k".repeat(len)).unwrap();
            let val = "v".repeat(len);
            assert_file_hashes_matches_capnp(&FileHashes(vec![(key.clone(), val.clone())]));
            assert_file_hashes_matches_capnp(&FileHashes(vec![(key, String::new())]));
            assert_file_hashes_matches_capnp(&FileHashes(vec![(
                turbopath::RelativeUnixPathBuf::new("a").unwrap(),
                val,
            )]));
        }

        // Combined entries covering all string lengths 0..=64
        let mut all_lengths: Vec<(turbopath::RelativeUnixPathBuf, String)> = (0..=64)
            .map(|len| {
                let key = turbopath::RelativeUnixPathBuf::new("k".repeat(len)).unwrap();
                let val = "v".repeat(64 - len);
                (key, val)
            })
            .collect();
        all_lengths.sort_by(|(a, _), (b, _)| a.cmp(b));
        assert_file_hashes_matches_capnp(&FileHashes(all_lengths));

        // Strings around and exceeding WORD_BUF_LEN (512 bytes) to exercise both
        // exact buffer boundaries and the large-string streaming branch.
        for len in [504, 511, 512, 513, 600, 607, 608] {
            let long_key = turbopath::RelativeUnixPathBuf::new("p".repeat(len)).unwrap();
            let long_val = "h".repeat(len);
            assert_file_hashes_matches_capnp(&FileHashes(vec![
                (
                    turbopath::RelativeUnixPathBuf::new("a/short.ts").unwrap(),
                    OID_A.to_string(),
                ),
                (long_key, long_val),
                (
                    turbopath::RelativeUnixPathBuf::new("z/tail.ts").unwrap(),
                    OID_B.to_string(),
                ),
            ]));
        }

        // 500 entries (exercises repeated word buffer flushes and multi-word offsets)
        let five_hundred = FileHashes(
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
        assert_file_hashes_matches_capnp(&five_hundred);
    }

    fn assert_task_hashable_matches_builder<'a>(make: impl Fn() -> TaskHashable<'a>) {
        let builder = make().into_builder().unwrap();
        let segments = builder.get_segments_for_output();
        assert_eq!(segments.len(), 1, "capnp builder output must be canonical");
        let expected = xxhash_rust::xxh64::xxh64(segments[0], 0);

        assert_eq!(make().try_hash_u64().unwrap(), expected);
        assert_eq!(make().hash(), hex::encode(expected.to_be_bytes()));
    }

    #[test]
    fn task_hashable_scratch_matches_into_builder() {
        let pass_through_args = vec!["--flag".to_string(), "val".to_string()];
        let env = vec!["NODE_ENV".to_string(), "CI".to_string()];
        let pass_through_env = vec!["HOME".to_string()];
        let command_override = vec!["pnpm".to_string(), "test".to_string()];
        let added_args = vec!["--filter".to_string(), "app".to_string()];
        let ci_enabled = ExperimentalCIConfig::Enabled(true);
        let ci_disabled = ExperimentalCIConfig::Enabled(false);

        // Minimal Strict with all optional fields unset and empty outputs
        assert_task_hashable_matches_builder(|| TaskHashable {
            global_hash: "global_hash",
            task_dependency_hashes: vec![],
            package_dir: None,
            hash_of_files: "hash_of_files",
            external_deps_hash: None,
            task: "build",
            outputs: TaskOutputs::default(),
            pass_through_args: &[],
            env: &[],
            resolved_env_vars: vec![],
            pass_through_env: &[],
            env_mode: EnvMode::Strict,
            command_override: &[],
            command_opt_out: false,
            experimental_ci: None,
            added_args: &[],
        });

        // Populated Strict & Loose with all optional fields, outputs, overrides,
        // experimental_ci, added_args
        for env_mode in [EnvMode::Strict, EnvMode::Loose] {
            for command_opt_out in [false, true] {
                for experimental_ci in [None, Some(&ci_enabled), Some(&ci_disabled)] {
                    assert_task_hashable_matches_builder(|| TaskHashable {
                        global_hash: "0123456789abcdef",
                        task_dependency_hashes: vec![Arc::from("dep_a"), Arc::from("dep_b")],
                        package_dir: Some(turbopath::RelativeUnixPathBuf::new("apps/web").unwrap()),
                        hash_of_files: "fedcba9876543210",
                        external_deps_hash: Some("ext_hash_123"),
                        task: "apps/web#build",
                        outputs: TaskOutputs {
                            inclusions: vec!["dist/**".to_string(), ".next/**".to_string()],
                            exclusions: vec!["!.next/cache/**".to_string()],
                        },
                        pass_through_args: &pass_through_args,
                        env: &env,
                        resolved_env_vars: vec![
                            "NODE_ENV=production".to_string(),
                            "CI=1".to_string(),
                        ],
                        pass_through_env: &pass_through_env,
                        env_mode,
                        command_override: &command_override,
                        command_opt_out,
                        experimental_ci,
                        added_args: &added_args,
                    });
                }
            }
        }

        // Large TaskHashable exceeding MAX_SCRATCH_WORDS to exercise heap fallback
        let large_resolved_env: Vec<String> = (0..1500)
            .map(|i| format!("TURBO_VAR_{i:04}=value_{i:04}_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"))
            .collect();
        let large_probe = TaskHashable {
            global_hash: "global_hash",
            task_dependency_hashes: vec![],
            package_dir: Some(turbopath::RelativeUnixPathBuf::new("packages/large").unwrap()),
            hash_of_files: "hash_of_files",
            external_deps_hash: Some("ext"),
            task: "build",
            outputs: TaskOutputs {
                inclusions: vec!["dist/**".to_string()],
                exclusions: vec![],
            },
            pass_through_args: &[],
            env: &[],
            resolved_env_vars: large_resolved_env.clone(),
            pass_through_env: &[],
            env_mode: EnvMode::Strict,
            command_override: &[],
            command_opt_out: false,
            experimental_ci: None,
            added_args: &[],
        };
        assert!(estimate_task_hashable_words(&large_probe) > MAX_SCRATCH_WORDS);
        assert_task_hashable_matches_builder(|| TaskHashable {
            global_hash: "global_hash",
            task_dependency_hashes: vec![],
            package_dir: Some(turbopath::RelativeUnixPathBuf::new("packages/large").unwrap()),
            hash_of_files: "hash_of_files",
            external_deps_hash: Some("ext"),
            task: "build",
            outputs: TaskOutputs {
                inclusions: vec!["dist/**".to_string()],
                exclusions: vec![],
            },
            pass_through_args: &[],
            env: &[],
            resolved_env_vars: large_resolved_env.clone(),
            pass_through_env: &[],
            env_mode: EnvMode::Strict,
            command_override: &[],
            command_opt_out: false,
            experimental_ci: None,
            added_args: &[],
        });
    }

    fn assert_global_hashable_matches_builder(hashable: &GlobalHashable<'_>) {
        let builder = hashable.clone().into_builder().unwrap();
        let segments = builder.get_segments_for_output();
        assert_eq!(segments.len(), 1, "capnp builder output must be canonical");
        let expected = xxhash_rust::xxh64::xxh64(segments[0], 0);

        assert_eq!(hashable.clone().try_hash_u64().unwrap(), expected);
        assert_eq!(hashable.clone().hash(), hex::encode(expected.to_be_bytes()));
    }

    #[test]
    fn global_hashable_scratch_matches_into_builder() {
        let empty_files = HashMap::new();
        let single_file: HashMap<_, _> = [(
            turbopath::RelativeUnixPathBuf::new("turbo.json").unwrap(),
            OID_A.to_string(),
        )]
        .into_iter()
        .collect();
        let multi_files: HashMap<_, _> = [
            (
                turbopath::RelativeUnixPathBuf::new("z.txt").unwrap(),
                OID_C.to_string(),
            ),
            (
                turbopath::RelativeUnixPathBuf::new("a.txt").unwrap(),
                OID_A.to_string(),
            ),
            (
                turbopath::RelativeUnixPathBuf::new("m.txt").unwrap(),
                OID_B.to_string(),
            ),
        ]
        .into_iter()
        .collect();

        let empty_engines = HashMap::new();
        let single_engine: HashMap<_, _> = [("node", ">=20")].into_iter().collect();
        let multi_engines: HashMap<_, _> =
            [("pnpm", "9.0.0"), ("node", ">=20")].into_iter().collect();

        let env = vec!["CI".to_string()];
        let pass_through_env = vec!["PATH".to_string()];

        for file_map in [&empty_files, &single_file, &multi_files] {
            for engines in [&empty_engines, &single_engine, &multi_engines] {
                for env_mode in [EnvMode::Strict, EnvMode::Loose] {
                    for framework_inference in [false, true] {
                        for global_configuration in [false, true] {
                            let hashable = GlobalHashable {
                                global_cache_key: "cache_key",
                                global_file_hash_map: file_map,
                                root_external_dependencies_hash: Some(OID_A),
                                root_internal_dependencies_hash: Some(OID_B),
                                engines: engines.clone(),
                                env: &env,
                                resolved_env_vars: vec!["CI=true".to_string()],
                                pass_through_env: &pass_through_env,
                                env_mode,
                                framework_inference,
                                global_configuration,
                            };
                            assert_global_hashable_matches_builder(&hashable);
                        }
                    }
                }
            }
        }

        // Large GlobalHashable exceeding MAX_SCRATCH_WORDS to exercise heap fallback
        let large_files: HashMap<_, _> = (0..1500)
            .map(|i| {
                (
                    turbopath::RelativeUnixPathBuf::new(format!("packages/pkg_{i:04}/file.ts"))
                        .unwrap(),
                    format!("{i:040x}"),
                )
            })
            .collect();
        let large_global = GlobalHashable {
            global_cache_key: "large_cache_key",
            global_file_hash_map: &large_files,
            root_external_dependencies_hash: None,
            root_internal_dependencies_hash: None,
            engines: multi_engines,
            env: &[],
            resolved_env_vars: vec![],
            pass_through_env: &[],
            env_mode: EnvMode::Strict,
            framework_inference: true,
            global_configuration: false,
        };
        assert!(estimate_global_hashable_words(&large_global) > MAX_SCRATCH_WORDS);
        assert_global_hashable_matches_builder(&large_global);
    }
}
