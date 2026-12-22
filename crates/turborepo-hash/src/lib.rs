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

fn hash_canonical_builder<A: capnp::message::Allocator>(message: &Builder<A>) -> u64 {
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

// Cap'n Proto signed 30-bit pointer offsets and unsigned 29-bit list/segment
// word counts share a maximum positive value of 2^29 - 1.
const MAX_CAPNP_WORDS: u64 = (1 << 29) - 1;
const WORD_BUF_LEN: usize = 512;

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
    fn flush(&mut self) {
        if self.pos > 0 {
            self.hasher.update(&self.buf[..self.pos]);
            self.pos = 0;
        }
    }

    #[inline]
    fn push_word(&mut self, word: u64) {
        if self.pos > WORD_BUF_LEN - 8 {
            self.flush();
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
                self.flush();
            }
            let mid = self.pos + bytes.len();
            self.buf[self.pos..mid].copy_from_slice(bytes);
            self.buf[mid..self.pos + total].fill(0);
            self.pos += total;
        } else {
            self.flush();
            self.hasher.update(bytes);
            self.hasher.update(&[0u8; 8][..pad]);
        }
    }

    #[inline]
    fn finish(mut self) -> u64 {
        self.flush();
        self.hasher.digest()
    }
}

#[inline]
fn encode_text_ptr(byte_len: usize, ptr_end_word: u64, text_cursor: &mut u64) -> Option<u64> {
    let len = (byte_len as u64)
        .checked_add(1)
        .filter(|&len| len <= MAX_CAPNP_WORDS)?;
    let off = *text_cursor - ptr_end_word;
    if off > MAX_CAPNP_WORDS {
        return None;
    }
    *text_cursor = text_cursor.checked_add(len.div_ceil(8))?;
    Some(1 | (off << 2) | (2 << 32) | (len << 35))
}

fn try_hash_file_hashes_streaming<T: AsRef<str>>(
    file_hashes: &[(turbopath::RelativeUnixPathBuf, T)],
) -> Option<u64> {
    if file_hashes.is_empty() {
        return Some(EMPTY_FILE_HASHES_XXH64);
    }

    let n = file_hashes.len() as u64;
    let list_words = n.checked_mul(2).filter(|&w| w <= MAX_CAPNP_WORDS)?;

    let mut stream = StreamingXxh64::new();
    // Word 0: root struct (0 data, 1 ptr); Word 1: composite list (2*n words);
    // Word 2: composite list tag (n elems, 0 data, 2 ptrs).
    stream.push_word(1 << 48);
    stream.push_word(1 | (7 << 32) | (list_words << 35));
    stream.push_word((n << 2) | (2 << 48));

    // Pass 1: entry pointer table (key @0, value @1).
    let mut text_cursor = list_words;
    for (i, (key, value)) in file_hashes.iter().enumerate() {
        let base = (i as u64) * 2;
        stream.push_word(encode_text_ptr(
            key.as_str().len(),
            base + 1,
            &mut text_cursor,
        )?);
        stream.push_word(encode_text_ptr(
            value.as_ref().len(),
            base + 2,
            &mut text_cursor,
        )?);
    }

    if text_cursor > MAX_CAPNP_WORDS - 3 {
        return None;
    }

    // Pass 2: NUL-terminated, 8-byte-padded text payloads in entry order.
    for (key, value) in file_hashes {
        stream.push_padded_text(key.as_str().as_bytes());
        stream.push_padded_text(value.as_ref().as_bytes());
    }

    Some(stream.finish())
}

fn hash_file_hashes_canonical<T: AsRef<str>>(
    file_hashes: &[(turbopath::RelativeUnixPathBuf, T)],
) -> Result<u64, Error> {
    debug_assert!(
        file_hashes.windows(2).all(|w| w[0].0 <= w[1].0),
        "FileHashes inner Vec must be sorted by key"
    );

    if let Some(digest) = try_hash_file_hashes_streaming(file_hashes) {
        return Ok(digest);
    }
    Ok(hash_canonical_builder(&file_hashes_builder(file_hashes)?))
}

fn file_hashes_builder<T: AsRef<str>>(
    file_hashes: &[(turbopath::RelativeUnixPathBuf, T)],
) -> Result<Builder<HeapAllocator>, Error> {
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

fn set_text_list<S: AsRef<str>>(mut list: capnp::text_list::Builder<'_>, items: &[S]) {
    for (i, item) in items.iter().enumerate() {
        list.set(i as u32, item.as_ref());
    }
}

fn heap_allocator_for_words(words: usize) -> HeapAllocator {
    if (1..=MAX_CAPNP_WORDS as usize).contains(&words) {
        HeapAllocator::default().first_segment_words(words as u32)
    } else {
        HeapAllocator::default()
    }
}

fn canonicalize_to_heap<T, A>(message: &::capnp::message::TypedBuilder<T, A>) -> Result<u64, Error>
where
    T: Owned,
    A: capnp::message::Allocator,
    for<'a> T::Reader<'a>: SetterInput<T>,
{
    let source_words = message.borrow_inner().size_in_words();
    let reader = message.get_root_as_reader().map_err(Error::Canonicalize)?;
    let mut canon = Builder::new(heap_allocator_for_words(source_words));
    canon
        .set_root_canonical::<T>(reader)
        .map_err(Error::Canonicalize)?;
    Ok(hash_canonical_builder(&canon))
}

fn hash_in_scratch<T>(
    (build_buf, canon_buf): &mut (Vec<capnp::Word>, Vec<capnp::Word>),
    estimated_words: usize,
    populate: impl FnOnce(T::Builder<'_>) -> Result<(), Error>,
) -> Result<u64, Error>
where
    T: Owned,
    for<'a> T::Reader<'a>: SetterInput<T>,
{
    let build_words = estimated_words.clamp(64, MAX_SCRATCH_WORDS);
    if build_buf.len() < build_words {
        build_buf.resize(build_words, capnp::word(0, 0, 0, 0, 0, 0, 0, 0));
    }
    let build_alloc = ScratchSpaceHeapAllocator::new(capnp::Word::words_to_bytes_mut(
        &mut build_buf[..build_words],
    ));
    let mut message = ::capnp::message::TypedBuilder::<T, _>::new(Builder::new(build_alloc));
    populate(message.init_root())?;

    let canon_words = message.borrow_inner().size_in_words().max(1);
    if canon_words > MAX_SCRATCH_WORDS {
        return canonicalize_to_heap(&message);
    }

    let reader = message.get_root_as_reader().map_err(Error::Canonicalize)?;
    if canon_buf.len() < canon_words {
        canon_buf.resize(canon_words, capnp::word(0, 0, 0, 0, 0, 0, 0, 0));
    }
    let canon_alloc = SingleSegmentAllocator::new(capnp::Word::words_to_bytes_mut(
        &mut canon_buf[..canon_words],
    ));
    let mut canon = Builder::new(canon_alloc);
    canon
        .set_root_canonical::<T>(reader)
        .map_err(Error::Canonicalize)?;
    Ok(hash_canonical_builder(&canon))
}

fn hash_with_scratch<T>(
    estimated_words: usize,
    populate: impl FnOnce(T::Builder<'_>) -> Result<(), Error>,
) -> Result<u64, Error>
where
    T: Owned,
    for<'a> T::Reader<'a>: SetterInput<T>,
{
    let mut populate = Some(populate);
    if estimated_words <= MAX_SCRATCH_WORDS
        && let Ok(Some(result)) = SCRATCH_BUFFERS.try_with(|cell| {
            let mut buffers = cell.try_borrow_mut().ok()?;
            let populate = populate.take()?;
            Some(hash_in_scratch::<T>(
                &mut buffers,
                estimated_words,
                populate,
            ))
        })
    {
        return result;
    }

    let Some(populate) = populate else {
        unreachable!("populate is only taken when scratch path returns Some");
    };
    let mut message = ::capnp::message::TypedBuilder::<T, HeapAllocator>::new(Builder::new(
        heap_allocator_for_words(estimated_words),
    ));
    populate(message.init_root())?;
    canonicalize_to_heap(&message)
}

fn estimate_task_hashable_words(t: &TaskHashable<'_>) -> usize {
    [
        32,
        text_words(t.global_hash),
        t.package_dir.as_ref().map_or(0, |p| text_words(p.as_str())),
        text_words(t.hash_of_files),
        t.external_deps_hash.map_or(0, text_words),
        text_words(t.task),
        text_list_words(&t.outputs.inclusions),
        text_list_words(&t.outputs.exclusions),
        text_list_words(&t.task_dependency_hashes),
        text_list_words(t.pass_through_args),
        text_list_words(t.env),
        text_list_words(&t.resolved_env_vars),
        text_list_words(t.pass_through_env),
        text_list_words(t.command_override),
        if t.experimental_ci.is_some() { 16 } else { 0 },
        text_list_words(t.added_args),
    ]
    .into_iter()
    .fold(0usize, usize::saturating_add)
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
        set_text_list(
            outputs
                .reborrow()
                .init_inclusions(task_hashable.outputs.inclusions.len() as u32),
            &task_hashable.outputs.inclusions,
        );
        set_text_list(
            outputs
                .reborrow()
                .init_exclusions(task_hashable.outputs.exclusions.len() as u32),
            &task_hashable.outputs.exclusions,
        );
    }

    set_text_list(
        builder
            .reborrow()
            .init_task_dependency_hashes(task_hashable.task_dependency_hashes.len() as u32),
        &task_hashable.task_dependency_hashes,
    );
    set_text_list(
        builder
            .reborrow()
            .init_pass_thru_args(task_hashable.pass_through_args.len() as u32),
        task_hashable.pass_through_args,
    );
    set_text_list(
        builder.reborrow().init_env(task_hashable.env.len() as u32),
        task_hashable.env,
    );
    set_text_list(
        builder
            .reborrow()
            .init_pass_thru_env(task_hashable.pass_through_env.len() as u32),
        task_hashable.pass_through_env,
    );
    set_text_list(
        builder
            .reborrow()
            .init_resolved_env_vars(task_hashable.resolved_env_vars.len() as u32),
        &task_hashable.resolved_env_vars,
    );

    // Only written when set: an explicitly initialized empty list is a
    // non-null pointer in capnp, encoded differently from the default
    // null pointer. Canonical form truncates trailing default-valued
    // fields, so guarding here keeps every existing task hash stable —
    // only tasks that actually use a `command` override hash
    // differently.
    if !task_hashable.command_override.is_empty() {
        set_text_list(
            builder
                .reborrow()
                .init_command_override(task_hashable.command_override.len() as u32),
            task_hashable.command_override,
        );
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
        set_text_list(
            builder
                .reborrow()
                .init_added_args(task_hashable.added_args.len() as u32),
            task_hashable.added_args,
        );
    }

    Ok(())
}

impl HashableMessage for TaskHashable<'_> {
    fn into_builder(self) -> Result<Builder<HeapAllocator>, Error> {
        let mut message =
            ::capnp::message::TypedBuilder::<proto_capnp::task_hashable::Owned>::new_default();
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

fn estimate_global_hashable_words(h: &GlobalHashable<'_>) -> usize {
    let mut words = [
        24,
        text_words(h.global_cache_key),
        h.root_external_dependencies_hash.map_or(0, text_words),
        h.root_internal_dependencies_hash.map_or(0, text_words),
        text_list_words(h.env),
        text_list_words(&h.resolved_env_vars),
        text_list_words(h.pass_through_env),
    ]
    .into_iter()
    .fold(0usize, usize::saturating_add);
    for (key, value) in h.global_file_hash_map {
        words = words
            .saturating_add(2)
            .saturating_add(text_words(key.as_str()))
            .saturating_add(text_words(value));
    }
    for (key, value) in &h.engines {
        words = words
            .saturating_add(2)
            .saturating_add(text_words(key))
            .saturating_add(text_words(value));
    }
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
        let mut sorted: Vec<_> = hashable.global_file_hash_map.iter().collect();
        sorted.sort_unstable_by(|a, b| a.0.cmp(b.0));

        for (i, (key, value)) in sorted.iter().enumerate() {
            let mut entry = entries.reborrow().get(i as u32);
            entry.set_key(key.as_str());
            entry.set_value(value);
        }
    }

    {
        let mut entries = builder
            .reborrow()
            .init_engines(hashable.engines.len() as u32);
        let mut sorted: Vec<_> = hashable.engines.iter().collect();
        sorted.sort_unstable_by(|a, b| a.0.cmp(b.0));

        for (i, (key, value)) in sorted.iter().enumerate() {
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

    set_text_list(
        builder.reborrow().init_env(hashable.env.len() as u32),
        hashable.env,
    );
    set_text_list(
        builder
            .reborrow()
            .init_resolved_env_vars(hashable.resolved_env_vars.len() as u32),
        &hashable.resolved_env_vars,
    );
    set_text_list(
        builder
            .reborrow()
            .init_pass_through_env(hashable.pass_through_env.len() as u32),
        hashable.pass_through_env,
    );

    builder.set_env_mode(hashable.env_mode.into());
    builder.set_framework_inference(hashable.framework_inference);
    builder.set_global_configuration(hashable.global_configuration);
}

impl HashableMessage for GlobalHashable<'_> {
    fn into_builder(self) -> Result<Builder<HeapAllocator>, Error> {
        let mut message =
            ::capnp::message::TypedBuilder::<proto_capnp::global_hashable::Owned>::new_default();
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
        estimate_global_hashable_words, estimate_task_hashable_words, hash_canonical_builder,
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

    fn assert_matches_builder<T: HashableMessage>(make: impl Fn() -> T) {
        let expected = hash_canonical_builder(&make().into_builder().unwrap());
        assert_eq!(make().try_hash_u64().unwrap(), expected);
        assert_eq!(make().hash(), hex::encode(expected.to_be_bytes()));
    }

    fn assert_file_hashes_matches_capnp<T: AsRef<str> + Clone>(file_hashes: &FileHashes<T>) {
        assert_matches_builder(|| file_hashes);
        assert_matches_builder(|| file_hashes.clone());
    }

    #[test]
    fn file_hashes_streaming_matches_capnp_builder() {
        assert_file_hashes_matches_capnp(&FileHashes::<String>(vec![]));
        assert_file_hashes_matches_capnp(&sorted_file_hashes(vec![("", "")]));
        assert_file_hashes_matches_capnp(&sorted_file_hashes(vec![
            ("a.txt", ""),
            ("b.txt", OID_A),
            ("c.txt", ""),
        ]));
        assert_file_hashes_matches_capnp(&sorted_file_hashes(vec![
            ("src/日本語/ファイル.ts", "ハッシュ値"),
            ("docs/café.md", OID_B),
            ("assets/🚀-icon.svg", OID_C),
            ("a/Ω.txt", ""),
        ]));

        // Alignment boundaries (mod 8 words and 32-byte xxh64 stripes).
        let mut all_lengths: Vec<(turbopath::RelativeUnixPathBuf, String)> = (0..=32)
            .map(|len| {
                let key = turbopath::RelativeUnixPathBuf::new("k".repeat(len)).unwrap();
                let val = "v".repeat(32 - len);
                assert_file_hashes_matches_capnp(&FileHashes(vec![(key.clone(), val.clone())]));
                (key, val)
            })
            .collect();
        all_lengths.sort_by(|(a, _), (b, _)| a.cmp(b));
        assert_file_hashes_matches_capnp(&FileHashes(all_lengths));

        // Exact WORD_BUF_LEN (512B) boundaries and large-string streaming branch.
        for len in [504, 511, 512, 513] {
            assert_file_hashes_matches_capnp(&FileHashes(vec![
                (
                    turbopath::RelativeUnixPathBuf::new("a/short.ts").unwrap(),
                    OID_A.to_string(),
                ),
                (
                    turbopath::RelativeUnixPathBuf::new("p".repeat(len)).unwrap(),
                    "h".repeat(len),
                ),
                (
                    turbopath::RelativeUnixPathBuf::new("z/tail.ts").unwrap(),
                    OID_B.to_string(),
                ),
            ]));
        }

        // Multi-flush table and multi-word pointer offsets.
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

    fn base_task_hashable() -> TaskHashable<'static> {
        TaskHashable {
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
        }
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

        assert_matches_builder(base_task_hashable);

        for env_mode in [EnvMode::Strict, EnvMode::Loose] {
            for command_opt_out in [false, true] {
                for experimental_ci in [None, Some(&ci_enabled), Some(&ci_disabled)] {
                    assert_matches_builder(|| TaskHashable {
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
                        resolved_env_vars: vec!["NODE_ENV=production".to_string()],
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

        // Exceeds MAX_SCRATCH_WORDS to exercise heap fallback.
        let large_resolved_env: Vec<String> = (0..1500)
            .map(|i| format!("TURBO_VAR_{i:04}=value_{i:04}_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"))
            .collect();
        let make_large = || TaskHashable {
            resolved_env_vars: large_resolved_env.clone(),
            ..base_task_hashable()
        };
        assert!(estimate_task_hashable_words(&make_large()) > MAX_SCRATCH_WORDS);
        assert_matches_builder(make_large);
    }

    #[test]
    fn global_hashable_scratch_matches_into_builder() {
        let empty_files = HashMap::new();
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
        let multi_engines: HashMap<_, _> =
            [("pnpm", "9.0.0"), ("node", ">=20")].into_iter().collect();
        let env = vec!["CI".to_string()];
        let pass_through_env = vec!["PATH".to_string()];

        for (file_map, engines, env_mode, flag) in [
            (&empty_files, &empty_engines, EnvMode::Strict, false),
            (&multi_files, &multi_engines, EnvMode::Strict, true),
            (&multi_files, &empty_engines, EnvMode::Loose, false),
            (&empty_files, &multi_engines, EnvMode::Loose, true),
        ] {
            let hashable = GlobalHashable {
                global_cache_key: "cache_key",
                global_file_hash_map: file_map,
                root_external_dependencies_hash: flag.then_some(OID_A),
                root_internal_dependencies_hash: flag.then_some(OID_B),
                engines: engines.clone(),
                env: &env,
                resolved_env_vars: vec!["CI=true".to_string()],
                pass_through_env: &pass_through_env,
                env_mode,
                framework_inference: flag,
                global_configuration: !flag,
            };
            assert_matches_builder(|| hashable.clone());
        }

        // Exceeds MAX_SCRATCH_WORDS to exercise heap fallback.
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
        assert_matches_builder(|| large_global.clone());
    }
}
