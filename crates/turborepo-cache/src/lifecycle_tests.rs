use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::{Arc, Mutex},
};

use bytes::Bytes;
use proptest::{
    prelude::*,
    test_runner::{Config as ProptestConfig, FileFailurePersistence, contextualize_config},
};
use tempfile::tempdir;
use tokio::sync::watch;
use turbopath::{AbsoluteSystemPath, AbsoluteSystemPathBuf, AnchoredSystemPathBuf};

use crate::{
    ArchivePathRemap, AsyncCache, CacheActions, CacheError, CacheHitMetadata, CacheSource,
    artifact_body::{Artifact, ArtifactBody},
    format::EntryPaths,
    fs::FSCache,
    http,
    multiplexer::{CacheMultiplexer, StoreTier},
    store::{
        ArtifactStore, BatchExistsResult, StoreAvailability, StoreFuture, StoreGet,
        WriteFailureDisposition,
    },
};

const KEYS: [&str; 4] = ["k0", "k1", "k2", "k3"];
const PATHS: [&str; 4] = [
    "out.txt",
    "dist/bundle.js",
    "nested/deep/data.bin",
    "empty.txt",
];
const SENTINEL_PATH: &str = "undeclared-sentinel.txt";
const SENTINEL_BYTES: &[u8] = b"keep-undeclared-file";

const DEFAULT_MULTIPLEXER_CASES: u32 = 64;
const EXTENDED_MULTIPLEXER_CASES: u32 = 512;
const DEFAULT_ASYNC_CASES: u32 = 48;
const EXTENDED_ASYNC_CASES: u32 = 256;
const DEFAULT_FIXTURE_CASES: u32 = 32;
const EXTENDED_FIXTURE_CASES: u32 = 256;

fn proptest_config(cases: u32) -> ProptestConfig {
    contextualize_config(ProptestConfig {
        cases,
        source_file: Some(file!()),
        failure_persistence: Some(Box::new(FileFailurePersistence::WithSource(
            "proptest-regressions",
        ))),
        ..ProptestConfig::default()
    })
}

fn test_runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BatchMode {
    Unsupported,
    Healthy,
    OmitAlternate,
    Error,
}

struct StoredEntry {
    bytes: Bytes,
    duration: u64,
    sha: Option<String>,
    dirty_hash: Option<String>,
}

struct StoreState {
    availability: StoreAvailability,
    write_fault: Option<WriteFailureDisposition>,
    read_error: bool,
    batch_mode: BatchMode,
    disable_after_batch: bool,
    entries: BTreeMap<String, StoredEntry>,
}

struct FaultyMemoryStore {
    name: &'static str,
    source: CacheSource,
    state: Mutex<StoreState>,
    write_gate: Mutex<Option<watch::Receiver<bool>>>,
    write_started: Mutex<Option<tokio::sync::mpsc::UnboundedSender<String>>>,
}

impl FaultyMemoryStore {
    fn new(
        name: &'static str,
        source: CacheSource,
        availability: StoreAvailability,
        batch_mode: BatchMode,
    ) -> Arc<Self> {
        Arc::new(Self {
            name,
            source,
            state: Mutex::new(StoreState {
                availability,
                write_fault: None,
                read_error: false,
                batch_mode,
                disable_after_batch: false,
                entries: BTreeMap::new(),
            }),
            write_gate: Mutex::new(None),
            write_started: Mutex::new(None),
        })
    }

    fn set_availability(&self, availability: StoreAvailability) {
        self.state.lock().unwrap().availability = availability;
    }

    fn set_write_fault(&self, fault: Option<WriteFailureDisposition>) {
        self.state.lock().unwrap().write_fault = fault;
    }

    fn set_read_error(&self, enabled: bool) {
        self.state.lock().unwrap().read_error = enabled;
    }

    fn set_disable_after_batch(&self, enabled: bool) {
        self.state.lock().unwrap().disable_after_batch = enabled;
    }

    fn corrupt_entry(&self, key: &str) {
        if let Some(entry) = self.state.lock().unwrap().entries.get_mut(key) {
            entry.bytes = Bytes::from_static(b"not-a-valid-zstd-archive");
        }
    }

    fn gate_writes(
        &self,
    ) -> (
        watch::Sender<bool>,
        tokio::sync::mpsc::UnboundedReceiver<String>,
    ) {
        let (gate_tx, gate_rx) = watch::channel(false);
        let (started_tx, started_rx) = tokio::sync::mpsc::unbounded_channel();
        *self.write_gate.lock().unwrap() = Some(gate_rx);
        *self.write_started.lock().unwrap() = Some(started_tx);
        (gate_tx, started_rx)
    }

    fn clear_write_gate(&self) {
        *self.write_gate.lock().unwrap() = None;
        *self.write_started.lock().unwrap() = None;
    }
}

fn synthetic_error(disposition: WriteFailureDisposition) -> CacheError {
    match disposition {
        WriteFailureDisposition::Report => CacheError::Local(crate::fs::Error::IO {
            operation: "synthetic_put",
            source: std::io::Error::other("synthetic write failure"),
            backtrace: std::backtrace::Backtrace::capture(),
        }),
        WriteFailureDisposition::Absorb => {
            CacheError::Remote(http::Error::ForbiddenRemoteCacheWrite)
        }
        WriteFailureDisposition::AbsorbIfOtherStoreSucceeded => {
            CacheError::Remote(http::Error::RemoteCacheUnavailable)
        }
    }
}

fn synthetic_read_error() -> CacheError {
    CacheError::Local(crate::fs::Error::IO {
        operation: "synthetic_read",
        source: std::io::Error::other("synthetic read failure"),
        backtrace: std::backtrace::Backtrace::capture(),
    })
}

impl ArtifactStore for FaultyMemoryStore {
    fn name(&self) -> &'static str {
        self.name
    }

    fn availability(&self) -> StoreAvailability {
        self.state.lock().unwrap().availability
    }

    fn exists<'a>(
        &'a self,
        key: &'a str,
    ) -> StoreFuture<'a, Result<Option<CacheHitMetadata>, CacheError>> {
        let state = self.state.lock().unwrap();
        if state.read_error {
            return Box::pin(std::future::ready(Err(synthetic_read_error())));
        }
        let hit = state.entries.get(key).map(|entry| CacheHitMetadata {
            source: self.source,
            time_saved: entry.duration,
            sha: entry.sha.clone(),
            dirty_hash: entry.dirty_hash.clone(),
        });
        Box::pin(std::future::ready(Ok(hit)))
    }

    fn supports_batch_exists(&self) -> bool {
        self.state.lock().unwrap().batch_mode != BatchMode::Unsupported
    }

    fn batch_exists<'a>(
        &'a self,
        keys: &'a [String],
    ) -> StoreFuture<'a, Option<BatchExistsResult>> {
        let mut state = self.state.lock().unwrap();
        let mode = state.batch_mode;
        if mode == BatchMode::Unsupported {
            return Box::pin(std::future::ready(None));
        }
        if state.disable_after_batch {
            state.availability = StoreAvailability::Disabled;
            return Box::pin(std::future::ready(Some(Err(synthetic_read_error()))));
        }
        if state.read_error || mode == BatchMode::Error {
            return Box::pin(std::future::ready(Some(Err(synthetic_read_error()))));
        }
        let mut map = HashMap::new();
        for (idx, key) in keys.iter().enumerate() {
            if mode == BatchMode::OmitAlternate && idx % 2 == 1 {
                continue;
            }
            let hit = state.entries.get(key).map(|entry| CacheHitMetadata {
                source: self.source,
                time_saved: entry.duration,
                sha: entry.sha.clone(),
                dirty_hash: entry.dirty_hash.clone(),
            });
            map.insert(key.clone(), hit);
        }
        Box::pin(std::future::ready(Some(Ok(map))))
    }

    fn get<'a>(
        &'a self,
        _anchor: &'a AbsoluteSystemPath,
        key: &'a str,
        _remap: &'a ArchivePathRemap,
    ) -> StoreFuture<'a, Result<Option<StoreGet>, CacheError>> {
        let state = self.state.lock().unwrap();
        if state.read_error {
            return Box::pin(std::future::ready(Err(synthetic_read_error())));
        }
        let got = state.entries.get(key).map(|entry| StoreGet::Archive {
            metadata: CacheHitMetadata {
                source: self.source,
                time_saved: entry.duration,
                sha: entry.sha.clone(),
                dirty_hash: entry.dirty_hash.clone(),
            },
            body: Arc::new(ArtifactBody::InMemory(entry.bytes.clone())),
            previous_manifest: None,
        });
        Box::pin(std::future::ready(Ok(got)))
    }

    fn put<'a>(
        &'a self,
        key: &'a str,
        artifact: &'a Arc<Artifact>,
        duration: u64,
        sha: Option<&'a str>,
        dirty_hash: Option<&'a str>,
    ) -> StoreFuture<'a, Result<(), CacheError>> {
        let gate = self.write_gate.lock().unwrap().clone();
        let started = self.write_started.lock().unwrap().clone();
        let key = key.to_owned();
        let artifact = Arc::clone(artifact);
        let sha = sha.map(str::to_owned);
        let dirty_hash = dirty_hash.map(str::to_owned);
        Box::pin(async move {
            if let Some(tx) = started {
                let _ = tx.send(key.clone());
            }
            if let Some(mut rx) = gate {
                let _ = rx.wait_for(|released| *released).await;
            }
            let fault = self.state.lock().unwrap().write_fault;
            if let Some(disposition) = fault {
                return Err(synthetic_error(disposition));
            }
            let mut bytes = Vec::new();
            artifact.body().copy_to(&mut bytes).map_err(|source| {
                CacheError::Local(crate::fs::Error::IO {
                    operation: "memory_put",
                    source,
                    backtrace: std::backtrace::Backtrace::capture(),
                })
            })?;
            self.state.lock().unwrap().entries.insert(
                key,
                StoredEntry {
                    bytes: Bytes::from(bytes),
                    duration,
                    sha,
                    dirty_hash,
                },
            );
            Ok(())
        })
    }

    fn classify_write_error(&self, _err: &CacheError) -> WriteFailureDisposition {
        self.state
            .lock()
            .unwrap()
            .write_fault
            .unwrap_or(WriteFailureDisposition::Report)
    }
}

#[derive(Debug, Clone)]
struct Payload {
    files: BTreeMap<String, Vec<u8>>,
    duration: u64,
    sha: Option<String>,
    dirty_hash: Option<String>,
}

#[derive(Debug, Clone)]
struct OracleEntry {
    files: BTreeMap<String, Vec<u8>>,
    duration: u64,
    sha: Option<String>,
    dirty_hash: Option<String>,
    corrupt: bool,
}

impl OracleEntry {
    fn from_payload(payload: &Payload) -> Self {
        Self {
            files: payload.files.clone(),
            duration: payload.duration,
            sha: payload.sha.clone(),
            dirty_hash: payload.dirty_hash.clone(),
            corrupt: false,
        }
    }

    fn metadata(&self, source: CacheSource) -> CacheHitMetadata {
        CacheHitMetadata {
            source,
            time_saved: self.duration,
            sha: self.sha.clone(),
            dirty_hash: self.dirty_hash.clone(),
        }
    }
}

#[derive(Debug, Clone)]
struct OracleTier {
    source: CacheSource,
    configured_read: bool,
    configured_write: bool,
    runtime: StoreAvailability,
    write_fault: Option<WriteFailureDisposition>,
    read_error: bool,
    entries: BTreeMap<String, OracleEntry>,
}

impl OracleTier {
    fn new(source: CacheSource, configured: CacheActions, runtime: StoreAvailability) -> Self {
        Self {
            source,
            configured_read: configured.read,
            configured_write: configured.write,
            runtime,
            write_fault: None,
            read_error: false,
            entries: BTreeMap::new(),
        }
    }

    fn can_read(&self) -> bool {
        self.configured_read
            && matches!(
                self.runtime,
                StoreAvailability::ReadWrite | StoreAvailability::ReadOnly
            )
    }

    fn can_write(&self) -> bool {
        self.configured_write
            && matches!(
                self.runtime,
                StoreAvailability::ReadWrite | StoreAvailability::WriteOnly
            )
    }
}

#[derive(Debug, Clone)]
struct ContentMapOracle {
    tiers: Vec<OracleTier>,
}

impl ContentMapOracle {
    fn new(tiers: Vec<OracleTier>) -> Self {
        Self { tiers }
    }

    fn put(&mut self, key: &str, payload: &Payload) -> bool {
        let mut writable_indices = Vec::new();
        for (idx, tier) in self.tiers.iter().enumerate() {
            if tier.can_write() {
                writable_indices.push(idx);
            }
        }
        if writable_indices.is_empty() {
            return true;
        }

        let mut any_succeeded = false;
        let mut failures = Vec::new();
        for idx in writable_indices {
            let tier = &mut self.tiers[idx];
            match tier.write_fault {
                None => {
                    tier.entries
                        .insert(key.to_owned(), OracleEntry::from_payload(payload));
                    any_succeeded = true;
                }
                Some(disposition) => failures.push(disposition),
            }
        }

        failures.into_iter().all(|disposition| match disposition {
            WriteFailureDisposition::Absorb => true,
            WriteFailureDisposition::AbsorbIfOtherStoreSucceeded => any_succeeded,
            WriteFailureDisposition::Report => false,
        })
    }

    fn exists(&self, key: &str) -> Option<CacheHitMetadata> {
        for tier in &self.tiers {
            if !tier.can_read() || tier.read_error {
                continue;
            }
            if let Some(entry) = tier.entries.get(key) {
                return Some(entry.metadata(tier.source));
            }
        }
        None
    }

    fn batch_exists(&self, keys: &[String]) -> Vec<Option<CacheHitMetadata>> {
        keys.iter().map(|key| self.exists(key)).collect()
    }

    fn fetch(&mut self, key: &str) -> Option<(CacheHitMetadata, BTreeMap<String, Vec<u8>>)> {
        let hit = self.tiers.iter().enumerate().find_map(|(idx, tier)| {
            if !tier.can_read() || tier.read_error {
                return None;
            }
            let entry = tier.entries.get(key)?;
            if entry.corrupt {
                return None;
            }
            Some((idx, entry.metadata(tier.source), entry.clone()))
        });

        let (hit_idx, metadata, entry) = hit?;
        let files = entry.files.clone();
        for earlier in &mut self.tiers[..hit_idx] {
            if earlier.can_write() && earlier.write_fault.is_none() {
                earlier.entries.insert(key.to_owned(), entry.clone());
            }
        }
        Some((metadata, files))
    }

    fn corrupt_entry(&mut self, tier: usize, key: &str) {
        if let Some(entry) = self.tiers[tier].entries.get_mut(key) {
            entry.corrupt = true;
        }
    }
}

struct AsyncOracle {
    content: ContentMapOracle,
    shut_down: bool,
    pending: Vec<(String, Payload)>,
}

impl AsyncOracle {
    fn new(content: ContentMapOracle) -> Self {
        Self {
            content,
            shut_down: false,
            pending: Vec::new(),
        }
    }

    fn is_pending(&self, key: &str) -> bool {
        self.pending.iter().any(|(k, _)| k == key)
    }

    fn has_any_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    fn enqueue_put(&mut self, key: &str, payload: Payload) -> bool {
        if self.shut_down {
            return false;
        }
        self.pending.push((key.to_owned(), payload));
        true
    }

    fn flush(&mut self) -> bool {
        if self.shut_down {
            return false;
        }
        for (key, payload) in self.pending.drain(..) {
            let _ = self.content.put(&key, &payload);
        }
        true
    }

    fn shutdown(&mut self) -> bool {
        if self.shut_down {
            return false;
        }
        for (key, payload) in self.pending.drain(..) {
            let _ = self.content.put(&key, &payload);
        }
        self.shut_down = true;
        true
    }
}

fn write_payload_files(
    anchor: &AbsoluteSystemPath,
    files: &BTreeMap<String, Vec<u8>>,
) -> Result<Vec<AnchoredSystemPathBuf>, TestCaseError> {
    let mut anchored = Vec::with_capacity(files.len());
    for (rel, bytes) in files {
        let rel_path = AnchoredSystemPathBuf::try_from(rel.as_str())
            .map_err(|e| TestCaseError::fail(format!("invalid path {rel}: {e}")))?;
        let full = anchor.resolve(&rel_path);
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent.as_std_path())
                .map_err(|e| TestCaseError::fail(format!("mkdir {parent}: {e}")))?;
        }
        std::fs::write(full.as_std_path(), bytes)
            .map_err(|e| TestCaseError::fail(format!("write {full}: {e}")))?;
        anchored.push(rel_path);
    }
    Ok(anchored)
}

fn write_sentinel(anchor: &AbsoluteSystemPath) -> Result<(), TestCaseError> {
    let sentinel = anchor.join_component(SENTINEL_PATH);
    std::fs::write(sentinel.as_std_path(), SENTINEL_BYTES)
        .map_err(|e| TestCaseError::fail(format!("write sentinel: {e}")))
}

fn check_restored_files(
    anchor: &AbsoluteSystemPath,
    returned: &[AnchoredSystemPathBuf],
    expected: &BTreeMap<String, Vec<u8>>,
) -> Result<(), TestCaseError> {
    let returned_set: BTreeSet<String> =
        returned.iter().map(|p| p.to_unix().into_inner()).collect();
    let expected_set: BTreeSet<String> = expected.keys().cloned().collect();
    prop_assert_eq!(returned_set, expected_set, "restored file list mismatch");

    for (rel, expected_bytes) in expected {
        let rel_path = AnchoredSystemPathBuf::try_from(rel.as_str())
            .map_err(|e| TestCaseError::fail(format!("invalid path {rel}: {e}")))?;
        let actual_bytes = std::fs::read(anchor.resolve(&rel_path).as_std_path())
            .map_err(|e| TestCaseError::fail(format!("read restored {rel}: {e}")))?;
        prop_assert_eq!(
            actual_bytes,
            expected_bytes.as_slice(),
            "restored file content mismatch for {}",
            rel
        );
    }

    let sentinel = std::fs::read(anchor.join_component(SENTINEL_PATH).as_std_path())
        .map_err(|e| TestCaseError::fail(format!("read sentinel: {e}")))?;
    prop_assert_eq!(
        sentinel,
        SENTINEL_BYTES,
        "undeclared sentinel file was modified"
    );
    Ok(())
}

fn actions_strategy() -> impl Strategy<Value = CacheActions> {
    (any::<bool>(), any::<bool>()).prop_map(|(read, write)| CacheActions { read, write })
}

fn availability_strategy() -> impl Strategy<Value = StoreAvailability> {
    prop_oneof![
        4 => Just(StoreAvailability::ReadWrite),
        2 => Just(StoreAvailability::ReadOnly),
        1 => Just(StoreAvailability::WriteOnly),
        1 => Just(StoreAvailability::Disabled),
    ]
}

fn write_fault_strategy() -> impl Strategy<Value = Option<WriteFailureDisposition>> {
    prop_oneof![
        4 => Just(None),
        1 => Just(Some(WriteFailureDisposition::Report)),
        1 => Just(Some(WriteFailureDisposition::Absorb)),
        1 => Just(Some(WriteFailureDisposition::AbsorbIfOtherStoreSucceeded)),
    ]
}

fn batch_mode_strategy() -> impl Strategy<Value = BatchMode> {
    prop_oneof![
        2 => Just(BatchMode::Unsupported),
        2 => Just(BatchMode::Healthy),
        1 => Just(BatchMode::OmitAlternate),
        1 => Just(BatchMode::Error),
    ]
}

#[derive(Debug, Clone)]
struct PayloadSpec {
    file_mask: u8,
    salt: u8,
    duration: u64,
    sha_variant: u8,
    dirty_variant: u8,
}

impl PayloadSpec {
    fn materialize(&self, seq: usize) -> Payload {
        let mut files = BTreeMap::new();
        let mask = if self.file_mask & 0x0F == 0 {
            1
        } else {
            self.file_mask & 0x0F
        };
        for (bit, rel) in PATHS.iter().enumerate() {
            if (mask & (1 << bit)) != 0 {
                // Distinct length per write sequence keeps RestoreManifest's
                // (size, mtime) validation immune to coarse filesystem ticks
                // when overwriting a key from a fresh source directory.
                let mut content = if *rel == "empty.txt" && seq == 0 {
                    Vec::new()
                } else {
                    format!("seq={seq};salt={};path={rel};", self.salt).into_bytes()
                };
                if *rel == "nested/deep/data.bin" {
                    content.extend_from_slice(&[0x00, 0x7f, 0x80, 0xff, self.salt]);
                }
                content.resize(content.len() + seq, b'+');
                files.insert((*rel).to_owned(), content);
            }
        }
        let sha = match self.sha_variant % 3 {
            0 => None,
            1 => Some(format!("sha-{seq}-{}", self.salt)),
            _ => Some("sha-shared".to_owned()),
        };
        let dirty_hash = match self.dirty_variant % 3 {
            0 => None,
            1 => Some(format!("dirty-{seq}")),
            _ => Some("dirty-shared".to_owned()),
        };
        Payload {
            files,
            duration: self.duration,
            sha,
            dirty_hash,
        }
    }
}

fn payload_spec_strategy() -> impl Strategy<Value = PayloadSpec> {
    (1u8..=15u8, any::<u8>(), 0u64..10_000u64, 0u8..3u8, 0u8..3u8).prop_map(
        |(file_mask, salt, duration, sha_variant, dirty_variant)| PayloadSpec {
            file_mask,
            salt,
            duration,
            sha_variant,
            dirty_variant,
        },
    )
}

#[derive(Debug, Clone)]
struct TierSpec {
    source: CacheSource,
    configured: CacheActions,
    runtime: StoreAvailability,
    batch_mode: BatchMode,
}

fn tier_spec_strategy() -> impl Strategy<Value = TierSpec> {
    (
        prop_oneof![Just(CacheSource::Local), Just(CacheSource::Remote)],
        actions_strategy(),
        availability_strategy(),
        batch_mode_strategy(),
    )
        .prop_map(|(source, configured, runtime, batch_mode)| TierSpec {
            source,
            configured,
            runtime,
            batch_mode,
        })
}

#[derive(Debug, Clone)]
enum MuxOp {
    Put {
        key: usize,
        payload: PayloadSpec,
    },
    Fetch {
        key: usize,
        dirty_workspace: bool,
    },
    Exists {
        key: usize,
    },
    BatchExists {
        key_mask: u8,
    },
    SetAvailability {
        tier: usize,
        availability: StoreAvailability,
    },
    SetWriteFault {
        tier: usize,
        fault: Option<WriteFailureDisposition>,
    },
    SetReadError {
        tier: usize,
        enabled: bool,
    },
    CorruptEntry {
        tier: usize,
        key: usize,
    },
}

fn mux_op_strategy() -> impl Strategy<Value = MuxOp> {
    prop_oneof![
        5 => (0usize..KEYS.len(), payload_spec_strategy())
            .prop_map(|(key, payload)| MuxOp::Put { key, payload }),
        5 => (0usize..KEYS.len(), any::<bool>())
            .prop_map(|(key, dirty_workspace)| MuxOp::Fetch { key, dirty_workspace }),
        3 => (0usize..KEYS.len()).prop_map(|key| MuxOp::Exists { key }),
        2 => (1u8..=15u8).prop_map(|key_mask| MuxOp::BatchExists { key_mask }),
        2 => (0usize..3usize, availability_strategy())
            .prop_map(|(tier, availability)| MuxOp::SetAvailability { tier, availability }),
        2 => (0usize..3usize, write_fault_strategy())
            .prop_map(|(tier, fault)| MuxOp::SetWriteFault { tier, fault }),
        2 => (0usize..3usize, any::<bool>())
            .prop_map(|(tier, enabled)| MuxOp::SetReadError { tier, enabled }),
        2 => (0usize..3usize, 0usize..KEYS.len())
            .prop_map(|(tier, key)| MuxOp::CorruptEntry { tier, key }),
    ]
}

fn check_multiplexer_history(
    rt: &tokio::runtime::Runtime,
    tier_specs: &[TierSpec],
    ops: &[MuxOp],
) -> Result<(), TestCaseError> {
    let work = tempdir().map_err(|e| TestCaseError::fail(format!("tempdir: {e}")))?;
    let work_root = AbsoluteSystemPathBuf::try_from(work.path())
        .map_err(|e| TestCaseError::fail(format!("root path: {e}")))?;

    let tier_names = ["tier0", "tier1", "tier2"];
    let mut stores = Vec::with_capacity(tier_specs.len());
    let mut tiers = Vec::with_capacity(tier_specs.len());
    let mut oracle_tiers = Vec::with_capacity(tier_specs.len());

    for (idx, spec) in tier_specs.iter().enumerate() {
        let store =
            FaultyMemoryStore::new(tier_names[idx], spec.source, spec.runtime, spec.batch_mode);
        tiers.push(StoreTier::new(store.clone(), spec.configured));
        stores.push(store);
        oracle_tiers.push(OracleTier::new(spec.source, spec.configured, spec.runtime));
    }

    let cache = CacheMultiplexer::from_stores(tiers);
    let mut oracle = ContentMapOracle::new(oracle_tiers);
    let mut write_seq = 0usize;
    let mut restore_seq = 0usize;

    rt.block_on(async {
        for op in ops {
            match op {
                MuxOp::Put { key, payload } => {
                    write_seq += 1;
                    let key_str = KEYS[*key];
                    let materialized = payload.materialize(write_seq);
                    let src_dir = work_root.join_components(&["src", &format!("w{write_seq}")]);
                    std::fs::create_dir_all(src_dir.as_std_path())
                        .map_err(|e| TestCaseError::fail(format!("mkdir src: {e}")))?;
                    let files = write_payload_files(&src_dir, &materialized.files)?;

                    let expect_ok = oracle.put(key_str, &materialized);
                    let actual = cache
                        .put(
                            &src_dir,
                            key_str,
                            &files,
                            materialized.duration,
                            materialized.sha.as_deref(),
                            materialized.dirty_hash.as_deref(),
                        )
                        .await;
                    prop_assert_eq!(
                        actual.is_ok(),
                        expect_ok,
                        "put({}) outcome mismatch: actual={:?}",
                        key_str,
                        actual
                    );
                }
                MuxOp::Fetch {
                    key,
                    dirty_workspace,
                } => {
                    restore_seq += 1;
                    let key_str = KEYS[*key];
                    let dst_dir = work_root.join_components(&["dst", &format!("r{restore_seq}")]);
                    std::fs::create_dir_all(dst_dir.as_std_path())
                        .map_err(|e| TestCaseError::fail(format!("mkdir dst: {e}")))?;
                    write_sentinel(&dst_dir)?;
                    if *dirty_workspace {
                        for rel in PATHS {
                            let p = dst_dir.resolve(&AnchoredSystemPathBuf::try_from(rel).unwrap());
                            if let Some(parent) = p.parent() {
                                std::fs::create_dir_all(parent.as_std_path()).unwrap();
                            }
                            std::fs::write(p.as_std_path(), b"stale-preexisting-content").unwrap();
                        }
                    }

                    let expected = oracle.fetch(key_str);
                    let actual = cache
                        .fetch(&dst_dir, key_str)
                        .await
                        .map_err(|e| TestCaseError::fail(format!("fetch({key_str}) error: {e}")))?;
                    match (expected, actual) {
                        (None, None) => {}
                        (Some((exp_meta, exp_files)), Some((act_meta, act_files))) => {
                            prop_assert_eq!(act_meta, exp_meta, "fetch({}) metadata", key_str);
                            check_restored_files(&dst_dir, &act_files, &exp_files)?;
                        }
                        (exp, act) => {
                            return Err(TestCaseError::fail(format!(
                                "fetch({key_str}) hit mismatch: expected {}, got {}",
                                exp.is_some(),
                                act.is_some()
                            )));
                        }
                    }
                }
                MuxOp::Exists { key } => {
                    let key_str = KEYS[*key];
                    let expected = oracle.exists(key_str);
                    let actual = cache.exists(key_str).await.map_err(|e| {
                        TestCaseError::fail(format!("exists({key_str}) error: {e}"))
                    })?;
                    prop_assert_eq!(actual, expected, "exists({}) mismatch", key_str);
                }
                MuxOp::BatchExists { key_mask } => {
                    let batch_keys: Vec<String> = KEYS
                        .iter()
                        .enumerate()
                        .filter(|(idx, _)| (key_mask & (1 << idx)) != 0)
                        .map(|(_, k)| (*k).to_owned())
                        .collect();
                    let expected = oracle.batch_exists(&batch_keys);
                    let actual = cache.batch_exists(&batch_keys).await;
                    prop_assert_eq!(actual, expected, "batch_exists mismatch");
                }
                MuxOp::SetAvailability { tier, availability } => {
                    let idx = *tier % stores.len();
                    stores[idx].set_availability(*availability);
                    oracle.tiers[idx].runtime = *availability;
                }
                MuxOp::SetWriteFault { tier, fault } => {
                    let idx = *tier % stores.len();
                    stores[idx].set_write_fault(*fault);
                    oracle.tiers[idx].write_fault = *fault;
                }
                MuxOp::SetReadError { tier, enabled } => {
                    let idx = *tier % stores.len();
                    stores[idx].set_read_error(*enabled);
                    oracle.tiers[idx].read_error = *enabled;
                }
                MuxOp::CorruptEntry { tier, key } => {
                    let idx = *tier % stores.len();
                    let key_str = KEYS[*key];
                    stores[idx].corrupt_entry(key_str);
                    oracle.corrupt_entry(idx, key_str);
                }
            }
        }

        let all_keys: Vec<String> = KEYS.iter().map(|k| (*k).to_owned()).collect();
        prop_assert_eq!(
            cache.batch_exists(&all_keys).await,
            oracle.batch_exists(&all_keys),
            "final batch_exists mismatch"
        );
        for key_str in KEYS {
            restore_seq += 1;
            let dst_dir = work_root.join_components(&["dst", &format!("final-{restore_seq}")]);
            std::fs::create_dir_all(dst_dir.as_std_path())
                .map_err(|e| TestCaseError::fail(format!("mkdir final dst: {e}")))?;
            write_sentinel(&dst_dir)?;
            let expected = oracle.fetch(key_str);
            let actual = cache
                .fetch(&dst_dir, key_str)
                .await
                .map_err(|e| TestCaseError::fail(format!("final fetch({key_str}): {e}")))?;
            match (expected, actual) {
                (None, None) => {}
                (Some((exp_meta, exp_files)), Some((act_meta, act_files))) => {
                    prop_assert_eq!(act_meta, exp_meta, "final fetch({}) metadata", key_str);
                    check_restored_files(&dst_dir, &act_files, &exp_files)?;
                }
                (exp, act) => {
                    return Err(TestCaseError::fail(format!(
                        "final fetch({key_str}) hit mismatch: expected {}, got {}",
                        exp.is_some(),
                        act.is_some()
                    )));
                }
            }
        }

        Ok(())
    })
}

#[derive(Debug, Clone)]
struct AsyncConfigSpec {
    local_actions: CacheActions,
    remote_actions: CacheActions,
    remote_runtime: StoreAvailability,
    remote_batch_mode: BatchMode,
    workers: usize,
}

fn async_config_strategy() -> impl Strategy<Value = AsyncConfigSpec> {
    (
        actions_strategy(),
        actions_strategy(),
        availability_strategy(),
        batch_mode_strategy(),
        1usize..=2usize,
    )
        .prop_map(
            |(local_actions, remote_actions, remote_runtime, remote_batch_mode, workers)| {
                AsyncConfigSpec {
                    local_actions,
                    remote_actions,
                    remote_runtime,
                    remote_batch_mode,
                    workers,
                }
            },
        )
}

#[derive(Debug, Clone)]
enum AsyncOp {
    Put { key: usize, payload: PayloadSpec },
    PutSnapshot { key: usize, payload: PayloadSpec },
    Wait,
    Fetch { key: usize },
    MutateWorkspace { key: usize },
    Exists { key: usize },
    BatchExists,
    CorruptLocalArchive { key: usize },
    SetRemoteAvailability(StoreAvailability),
    SetRemoteWriteFault(Option<WriteFailureDisposition>),
    SetRemoteReadError(bool),
    Shutdown,
}

fn async_op_strategy() -> impl Strategy<Value = AsyncOp> {
    prop_oneof![
        5 => (0usize..KEYS.len(), payload_spec_strategy())
            .prop_map(|(key, payload)| AsyncOp::Put { key, payload }),
        3 => (0usize..KEYS.len(), payload_spec_strategy())
            .prop_map(|(key, payload)| AsyncOp::PutSnapshot { key, payload }),
        4 => Just(AsyncOp::Wait),
        5 => (0usize..KEYS.len()).prop_map(|key| AsyncOp::Fetch { key }),
        2 => (0usize..KEYS.len()).prop_map(|key| AsyncOp::MutateWorkspace { key }),
        3 => (0usize..KEYS.len()).prop_map(|key| AsyncOp::Exists { key }),
        2 => Just(AsyncOp::BatchExists),
        2 => (0usize..KEYS.len()).prop_map(|key| AsyncOp::CorruptLocalArchive { key }),
        2 => availability_strategy().prop_map(AsyncOp::SetRemoteAvailability),
        2 => write_fault_strategy().prop_map(AsyncOp::SetRemoteWriteFault),
        2 => any::<bool>().prop_map(AsyncOp::SetRemoteReadError),
        2 => Just(AsyncOp::Shutdown),
    ]
}

fn check_async_cache_history(
    rt: &tokio::runtime::Runtime,
    cfg: &AsyncConfigSpec,
    ops: &[AsyncOp],
) -> Result<(), TestCaseError> {
    let work = tempdir().map_err(|e| TestCaseError::fail(format!("tempdir: {e}")))?;
    let work_root = AbsoluteSystemPathBuf::try_from(work.path())
        .map_err(|e| TestCaseError::fail(format!("root path: {e}")))?;

    let fs_cache = Arc::new(
        FSCache::new(".turbo/cache".into(), &work_root, None)
            .map_err(|e| TestCaseError::fail(format!("FSCache::new: {e}")))?,
    );
    let remote = FaultyMemoryStore::new(
        "remote",
        CacheSource::Remote,
        cfg.remote_runtime,
        cfg.remote_batch_mode,
    );

    let mux = Arc::new(CacheMultiplexer::from_stores(vec![
        StoreTier::new(fs_cache.clone(), cfg.local_actions),
        StoreTier::new(remote.clone(), cfg.remote_actions),
    ]));

    let mut oracle = AsyncOracle::new(ContentMapOracle::new(vec![
        OracleTier::new(
            CacheSource::Local,
            cfg.local_actions,
            StoreAvailability::ReadWrite,
        ),
        OracleTier::new(CacheSource::Remote, cfg.remote_actions, cfg.remote_runtime),
    ]));

    let workspace = work_root.join_component("workspace");
    std::fs::create_dir_all(workspace.as_std_path())
        .map_err(|e| TestCaseError::fail(format!("mkdir workspace: {e}")))?;
    write_sentinel(&workspace)?;

    let mut write_seq = 0usize;

    rt.block_on(async {
        let cache = AsyncCache::from_multiplexer(mux, cfg.workers);

        for op in ops {
            match op {
                AsyncOp::Put { key, payload } => {
                    let key_str = KEYS[*key];
                    if cfg.workers > 1 && oracle.is_pending(key_str) && !oracle.shut_down {
                        cache
                            .wait()
                            .await
                            .map_err(|e| TestCaseError::fail(format!("pre-overwrite wait: {e}")))?;
                        prop_assert!(oracle.flush());
                    }
                    write_seq += 1;
                    let materialized = payload.materialize(write_seq);
                    let src_dir = work_root.join_components(&["src", &format!("w{write_seq}")]);
                    std::fs::create_dir_all(src_dir.as_std_path())
                        .map_err(|e| TestCaseError::fail(format!("mkdir src: {e}")))?;
                    let files = write_payload_files(&src_dir, &materialized.files)?;

                    let expect_ok = oracle.enqueue_put(key_str, materialized.clone());
                    let actual = cache
                        .put(
                            src_dir,
                            key_str.to_owned(),
                            files,
                            materialized.duration,
                            materialized.sha.clone(),
                            materialized.dirty_hash.clone(),
                        )
                        .await;
                    if expect_ok {
                        prop_assert!(actual.is_ok(), "put({key_str}) failed: {actual:?}");
                    } else {
                        prop_assert!(
                            matches!(actual, Err(CacheError::CacheShuttingDown)),
                            "post-shutdown put expected CacheShuttingDown, got {actual:?}"
                        );
                    }
                }
                AsyncOp::PutSnapshot { key, payload } => {
                    let key_str = KEYS[*key];
                    if cfg.workers > 1 && oracle.is_pending(key_str) && !oracle.shut_down {
                        cache
                            .wait()
                            .await
                            .map_err(|e| TestCaseError::fail(format!("pre-snapshot wait: {e}")))?;
                        prop_assert!(oracle.flush());
                    }
                    write_seq += 1;
                    let mut materialized = payload.materialize(write_seq);
                    materialized.duration = 0;
                    materialized.sha = None;
                    materialized.dirty_hash = None;

                    let snapshot =
                        tempdir().map_err(|e| TestCaseError::fail(format!("snapshot dir: {e}")))?;
                    let snap_anchor = AbsoluteSystemPathBuf::try_from(snapshot.path())
                        .map_err(|e| TestCaseError::fail(format!("snapshot anchor: {e}")))?;
                    let files = write_payload_files(&snap_anchor, &materialized.files)?;

                    let expect_ok = oracle.enqueue_put(key_str, materialized);
                    let actual = cache
                        .put_snapshot(snapshot, key_str.to_owned(), files)
                        .await;
                    if expect_ok {
                        prop_assert!(actual.is_ok(), "put_snapshot({key_str}) failed: {actual:?}");
                    } else {
                        prop_assert!(
                            matches!(actual, Err(CacheError::CacheShuttingDown)),
                            "post-shutdown put_snapshot expected CacheShuttingDown, got {actual:?}"
                        );
                    }
                }
                AsyncOp::Wait => {
                    let expect_ok = oracle.flush();
                    let actual = cache.wait().await;
                    if expect_ok {
                        prop_assert!(actual.is_ok(), "wait() failed: {actual:?}");
                    } else {
                        prop_assert!(
                            matches!(actual, Err(CacheError::CacheShuttingDown)),
                            "post-shutdown wait expected CacheShuttingDown, got {actual:?}"
                        );
                    }
                }
                AsyncOp::Fetch { key } => {
                    let key_str = KEYS[*key];
                    if oracle.is_pending(key_str) {
                        continue;
                    }
                    let expected = oracle.content.fetch(key_str);
                    let actual = cache
                        .fetch(&workspace, key_str)
                        .await
                        .map_err(|e| TestCaseError::fail(format!("fetch({key_str}): {e}")))?;
                    match (expected, actual) {
                        (None, None) => {}
                        (Some((exp_meta, exp_files)), Some((act_meta, act_files))) => {
                            prop_assert_eq!(act_meta, exp_meta, "fetch({}) metadata", key_str);
                            check_restored_files(&workspace, &act_files, &exp_files)?;
                        }
                        (exp, act) => {
                            return Err(TestCaseError::fail(format!(
                                "fetch({key_str}) hit mismatch: expected {}, got {}",
                                exp.is_some(),
                                act.is_some()
                            )));
                        }
                    }
                }
                AsyncOp::MutateWorkspace { key } => {
                    let rel = PATHS[*key % PATHS.len()];
                    let target = workspace.resolve(&AnchoredSystemPathBuf::try_from(rel).unwrap());
                    if let Some(parent) = target.parent() {
                        std::fs::create_dir_all(parent.as_std_path())
                            .map_err(|e| TestCaseError::fail(format!("mkdir mutate: {e}")))?;
                    }
                    let mut existing = std::fs::read(target.as_std_path()).unwrap_or_default();
                    existing.extend_from_slice(b"-mutated-workspace");
                    std::fs::write(target.as_std_path(), existing)
                        .map_err(|e| TestCaseError::fail(format!("mutate {rel}: {e}")))?;
                }
                AsyncOp::Exists { key } => {
                    let key_str = KEYS[*key];
                    if oracle.is_pending(key_str) {
                        continue;
                    }
                    let expected = oracle.content.exists(key_str);
                    let actual = cache
                        .exists(key_str)
                        .await
                        .map_err(|e| TestCaseError::fail(format!("exists({key_str}): {e}")))?;
                    prop_assert_eq!(actual, expected, "exists({}) mismatch", key_str);
                }
                AsyncOp::BatchExists => {
                    let check_keys: Vec<String> = KEYS
                        .iter()
                        .filter(|k| !oracle.is_pending(k))
                        .map(|k| (*k).to_owned())
                        .collect();
                    let expected = oracle.content.batch_exists(&check_keys);
                    let actual = cache.batch_exists(&check_keys).await;
                    prop_assert_eq!(actual, expected, "batch_exists mismatch");
                }
                AsyncOp::CorruptLocalArchive { key } => {
                    let key_str = KEYS[*key];
                    if oracle.is_pending(key_str) {
                        continue;
                    }
                    let paths = EntryPaths::new(fs_cache.cache_directory(), key_str);
                    if paths.archive().as_path().exists() {
                        std::fs::write(paths.archive().as_std_path(), b"corrupt-zstd-archive")
                            .map_err(|e| TestCaseError::fail(format!("corrupt archive: {e}")))?;
                        let _ = std::fs::remove_file(paths.manifest().as_std_path());
                        oracle.content.corrupt_entry(0, key_str);
                    }
                }
                AsyncOp::SetRemoteAvailability(availability) => {
                    if oracle.has_any_pending() {
                        continue;
                    }
                    remote.set_availability(*availability);
                    oracle.content.tiers[1].runtime = *availability;
                }
                AsyncOp::SetRemoteWriteFault(fault) => {
                    if oracle.has_any_pending() {
                        continue;
                    }
                    remote.set_write_fault(*fault);
                    oracle.content.tiers[1].write_fault = *fault;
                }
                AsyncOp::SetRemoteReadError(enabled) => {
                    if oracle.has_any_pending() {
                        continue;
                    }
                    remote.set_read_error(*enabled);
                    oracle.content.tiers[1].read_error = *enabled;
                }
                AsyncOp::Shutdown => {
                    let expect_ok = oracle.shutdown();
                    let actual = cache.shutdown().await;
                    if expect_ok {
                        prop_assert!(actual.is_ok(), "shutdown() failed: {actual:?}");
                    } else {
                        prop_assert!(
                            matches!(actual, Err(CacheError::CacheShuttingDown)),
                            "repeat shutdown expected CacheShuttingDown, got {actual:?}"
                        );
                    }
                }
            }
        }

        if !oracle.shut_down {
            prop_assert!(oracle.shutdown());
            cache
                .shutdown()
                .await
                .map_err(|e| TestCaseError::fail(format!("final shutdown: {e}")))?;
        }

        prop_assert!(matches!(
            cache.wait().await,
            Err(CacheError::CacheShuttingDown)
        ));
        prop_assert!(matches!(
            cache.shutdown().await,
            Err(CacheError::CacheShuttingDown)
        ));

        let all_keys: Vec<String> = KEYS.iter().map(|k| (*k).to_owned()).collect();
        prop_assert_eq!(
            cache.batch_exists(&all_keys).await,
            oracle.content.batch_exists(&all_keys),
            "post-shutdown batch_exists mismatch"
        );

        for key_str in KEYS {
            let expected = oracle.content.fetch(key_str);
            let actual = cache
                .fetch(&workspace, key_str)
                .await
                .map_err(|e| TestCaseError::fail(format!("post-shutdown fetch({key_str}): {e}")))?;
            match (expected, actual) {
                (None, None) => {}
                (Some((exp_meta, exp_files)), Some((act_meta, act_files))) => {
                    prop_assert_eq!(act_meta, exp_meta, "post-shutdown fetch({}) meta", key_str);
                    check_restored_files(&workspace, &act_files, &exp_files)?;
                }
                (exp, act) => {
                    return Err(TestCaseError::fail(format!(
                        "post-shutdown fetch({key_str}) hit mismatch: expected {}, got {}",
                        exp.is_some(),
                        act.is_some()
                    )));
                }
            }
        }

        Ok(())
    })
}

const FIXTURE_FILE_PATHS: [&str; 5] = [
    "root.txt",
    "empty.txt",
    "dir/nested.bin",
    "dir/sub/deep.txt",
    "bin/script.sh",
];
const FIXTURE_EMPTY_DIRS: [&str; 2] = ["empty_dir", "dir/empty_sub"];

#[derive(Debug, Clone)]
struct GeneratedFile {
    path_idx: usize,
    bytes: Vec<u8>,
    executable: bool,
}

#[derive(Debug, Clone)]
struct GeneratedFixture {
    files: Vec<GeneratedFile>,
    empty_dir_mask: u8,
    include_root_symlink: bool,
    include_nested_symlink: bool,
}

fn fixture_strategy() -> impl Strategy<Value = GeneratedFixture> {
    (
        proptest::collection::vec(
            (
                0usize..FIXTURE_FILE_PATHS.len(),
                proptest::collection::vec(any::<u8>(), 0..64),
                any::<bool>(),
            ),
            1..=5,
        ),
        0u8..4u8,
        any::<bool>(),
        any::<bool>(),
    )
        .prop_map(
            |(raw_files, empty_dir_mask, include_root_symlink, include_nested_symlink)| {
                let mut dedup: BTreeMap<usize, GeneratedFile> = BTreeMap::new();
                for (path_idx, bytes, executable) in raw_files {
                    dedup.insert(
                        path_idx,
                        GeneratedFile {
                            path_idx,
                            bytes,
                            executable,
                        },
                    );
                }
                GeneratedFixture {
                    files: dedup.into_values().collect(),
                    empty_dir_mask,
                    include_root_symlink,
                    include_nested_symlink,
                }
            },
        )
}

fn assert_fixture_matches(
    anchor: &AbsoluteSystemPath,
    expected_files: &BTreeMap<String, (Vec<u8>, bool)>,
    expected_dirs: &[&str],
    expected_symlinks: &BTreeMap<String, String>,
) -> Result<(), TestCaseError> {
    for (rel, (bytes, executable)) in expected_files {
        let full = anchor.resolve(&AnchoredSystemPathBuf::try_from(rel.as_str()).unwrap());
        let meta = std::fs::symlink_metadata(full.as_std_path())
            .map_err(|e| TestCaseError::fail(format!("metadata {rel}: {e}")))?;
        prop_assert!(meta.is_file(), "{rel} should be a regular file");
        let actual = std::fs::read(full.as_std_path())
            .map_err(|e| TestCaseError::fail(format!("read {rel}: {e}")))?;
        prop_assert_eq!(actual, bytes.as_slice(), "content mismatch for {}", rel);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let is_exec = (meta.permissions().mode() & 0o100) != 0;
            prop_assert_eq!(is_exec, *executable, "executable bit mismatch for {}", rel);
        }
        #[cfg(not(unix))]
        let _ = executable;
    }

    for dir in expected_dirs {
        let full = anchor.resolve(&AnchoredSystemPathBuf::try_from(*dir).unwrap());
        let meta = std::fs::symlink_metadata(full.as_std_path())
            .map_err(|e| TestCaseError::fail(format!("dir metadata {dir}: {e}")))?;
        prop_assert!(meta.is_dir(), "{dir} should be a directory");
    }

    #[cfg(unix)]
    for (rel, expected_target) in expected_symlinks {
        let full = anchor.resolve(&AnchoredSystemPathBuf::try_from(rel.as_str()).unwrap());
        let meta = std::fs::symlink_metadata(full.as_std_path())
            .map_err(|e| TestCaseError::fail(format!("symlink metadata {rel}: {e}")))?;
        prop_assert!(meta.is_symlink(), "{rel} should be a symlink");
        let actual_target = std::fs::read_link(full.as_std_path())
            .map_err(|e| TestCaseError::fail(format!("read_link {rel}: {e}")))?;
        let actual_target_str = actual_target.to_string_lossy();
        prop_assert_eq!(
            actual_target_str.as_ref(),
            expected_target.as_str(),
            "symlink target mismatch for {}",
            rel
        );
    }
    #[cfg(not(unix))]
    let _ = expected_symlinks;

    let sentinel = std::fs::read(anchor.join_component(SENTINEL_PATH).as_std_path())
        .map_err(|e| TestCaseError::fail(format!("read sentinel: {e}")))?;
    prop_assert_eq!(sentinel, SENTINEL_BYTES);
    Ok(())
}

fn check_fixture_round_trip(
    rt: &tokio::runtime::Runtime,
    fixture: &GeneratedFixture,
) -> Result<(), TestCaseError> {
    let work = tempdir().map_err(|e| TestCaseError::fail(format!("tempdir: {e}")))?;
    let work_root = AbsoluteSystemPathBuf::try_from(work.path())
        .map_err(|e| TestCaseError::fail(format!("root: {e}")))?;
    let src = work_root.join_component("src");
    let dst = work_root.join_component("dst");
    let conflicting_dst = work_root.join_component("conflicting_dst");
    for dir in [&src, &dst, &conflicting_dst] {
        std::fs::create_dir_all(dir.as_std_path())
            .map_err(|e| TestCaseError::fail(format!("mkdir: {e}")))?;
    }
    write_sentinel(&dst)?;
    write_sentinel(&conflicting_dst)?;

    let mut expected_files = BTreeMap::new();
    let mut declared = Vec::new();

    for file in &fixture.files {
        let rel = FIXTURE_FILE_PATHS[file.path_idx];
        let rel_path = AnchoredSystemPathBuf::try_from(rel).unwrap();
        let full = src.resolve(&rel_path);
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent.as_std_path())
                .map_err(|e| TestCaseError::fail(format!("mkdir parent: {e}")))?;
        }
        std::fs::write(full.as_std_path(), &file.bytes)
            .map_err(|e| TestCaseError::fail(format!("write src: {e}")))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = if file.executable { 0o755 } else { 0o644 };
            std::fs::set_permissions(full.as_std_path(), std::fs::Permissions::from_mode(mode))
                .map_err(|e| TestCaseError::fail(format!("chmod: {e}")))?;
        }
        expected_files.insert(rel.to_owned(), (file.bytes.clone(), file.executable));
        declared.push(rel_path);
    }

    let mut expected_dirs = Vec::new();
    for (bit, dir) in FIXTURE_EMPTY_DIRS.iter().enumerate() {
        if (fixture.empty_dir_mask & (1 << bit)) != 0 {
            let rel_path = AnchoredSystemPathBuf::try_from(*dir).unwrap();
            std::fs::create_dir_all(src.resolve(&rel_path).as_std_path())
                .map_err(|e| TestCaseError::fail(format!("mkdir empty dir: {e}")))?;
            expected_dirs.push(*dir);
            declared.push(rel_path);
        }
    }

    let mut expected_symlinks = BTreeMap::new();
    #[cfg(unix)]
    {
        let first_target = expected_files.keys().next().unwrap().clone();
        if fixture.include_root_symlink {
            let link_rel = "link-to-first";
            let link_path = AnchoredSystemPathBuf::try_from(link_rel).unwrap();
            std::os::unix::fs::symlink(&first_target, src.resolve(&link_path).as_std_path())
                .map_err(|e| TestCaseError::fail(format!("symlink root: {e}")))?;
            expected_symlinks.insert(link_rel.to_owned(), first_target.clone());
            declared.push(link_path);
        }
        if fixture.include_nested_symlink {
            let link_rel = "links/nested-link";
            let link_path = AnchoredSystemPathBuf::try_from(link_rel).unwrap();
            let target = format!("../{first_target}");
            let full = src.resolve(&link_path);
            std::fs::create_dir_all(full.parent().unwrap().as_std_path())
                .map_err(|e| TestCaseError::fail(format!("mkdir links: {e}")))?;
            std::os::unix::fs::symlink(&target, full.as_std_path())
                .map_err(|e| TestCaseError::fail(format!("symlink nested: {e}")))?;
            expected_symlinks.insert(link_rel.to_owned(), target);
            declared.push(link_path);
        }
    }

    for rel in expected_files.keys() {
        let rel_path = AnchoredSystemPathBuf::try_from(rel.as_str()).unwrap();
        let full = conflicting_dst.resolve(&rel_path);
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent.as_std_path()).unwrap();
        }
        std::fs::write(full.as_std_path(), b"conflicting-old-bytes").unwrap();
    }

    let fs_cache = Arc::new(
        FSCache::new(".turbo/cache".into(), &work_root, None)
            .map_err(|e| TestCaseError::fail(format!("FSCache::new: {e}")))?,
    );
    let mux = Arc::new(CacheMultiplexer::from_stores(vec![StoreTier::new(
        fs_cache,
        CacheActions::enabled(),
    )]));

    let expected_paths: BTreeSet<String> =
        declared.iter().map(|p| p.to_unix().into_inner()).collect();

    rt.block_on(async {
        let cache = AsyncCache::from_multiplexer(mux, 1);
        cache
            .put(
                src,
                "fixture-key".to_owned(),
                declared,
                77,
                Some("fix-sha".to_owned()),
                None,
            )
            .await
            .map_err(|e| TestCaseError::fail(format!("put: {e}")))?;
        cache
            .wait()
            .await
            .map_err(|e| TestCaseError::fail(format!("wait: {e}")))?;

        let (meta, restored) = cache
            .fetch(&dst, "fixture-key")
            .await
            .map_err(|e| TestCaseError::fail(format!("first fetch: {e}")))?
            .ok_or_else(|| TestCaseError::fail("expected local hit"))?;
        prop_assert_eq!(meta.source, CacheSource::Local);
        prop_assert_eq!(meta.time_saved, 77);
        prop_assert_eq!(
            restored
                .iter()
                .map(|p| p.to_unix().into_inner())
                .collect::<BTreeSet<_>>(),
            expected_paths.clone()
        );
        assert_fixture_matches(&dst, &expected_files, &expected_dirs, &expected_symlinks)?;

        let (_, fast_restored) = cache
            .fetch(&dst, "fixture-key")
            .await
            .map_err(|e| TestCaseError::fail(format!("fast-path fetch: {e}")))?
            .ok_or_else(|| TestCaseError::fail("expected unchanged local hit"))?;
        prop_assert_eq!(
            fast_restored
                .iter()
                .map(|p| p.to_unix().into_inner())
                .collect::<BTreeSet<_>>(),
            expected_paths.clone()
        );
        assert_fixture_matches(&dst, &expected_files, &expected_dirs, &expected_symlinks)?;

        let first_file = expected_files.keys().next().unwrap().clone();
        let first_full =
            dst.resolve(&AnchoredSystemPathBuf::try_from(first_file.as_str()).unwrap());
        let mut tampered = expected_files[&first_file].0.clone();
        tampered.extend_from_slice(b"-tampered");
        std::fs::write(first_full.as_std_path(), tampered)
            .map_err(|e| TestCaseError::fail(format!("tamper file: {e}")))?;
        if let Some(second_file) = expected_files.keys().nth(1) {
            let second_full =
                dst.resolve(&AnchoredSystemPathBuf::try_from(second_file.as_str()).unwrap());
            std::fs::remove_file(second_full.as_std_path())
                .map_err(|e| TestCaseError::fail(format!("delete second file: {e}")))?;
        }

        let (_, repaired) = cache
            .fetch(&dst, "fixture-key")
            .await
            .map_err(|e| TestCaseError::fail(format!("repair fetch: {e}")))?
            .ok_or_else(|| TestCaseError::fail("expected repair hit"))?;
        prop_assert_eq!(
            repaired
                .iter()
                .map(|p| p.to_unix().into_inner())
                .collect::<BTreeSet<_>>(),
            expected_paths.clone()
        );
        assert_fixture_matches(&dst, &expected_files, &expected_dirs, &expected_symlinks)?;

        let (_, overwritten) = cache
            .fetch(&conflicting_dst, "fixture-key")
            .await
            .map_err(|e| TestCaseError::fail(format!("conflict fetch: {e}")))?
            .ok_or_else(|| TestCaseError::fail("expected conflict hit"))?;
        prop_assert_eq!(
            overwritten
                .iter()
                .map(|p| p.to_unix().into_inner())
                .collect::<BTreeSet<_>>(),
            expected_paths
        );
        assert_fixture_matches(
            &conflicting_dst,
            &expected_files,
            &expected_dirs,
            &expected_symlinks,
        )?;

        cache
            .shutdown()
            .await
            .map_err(|e| TestCaseError::fail(format!("shutdown: {e}")))?;
        Ok(())
    })
}

#[test]
fn multiplexer_lifecycle_matches_independent_content_map() {
    let rt = test_runtime();
    proptest!(
        proptest_config(DEFAULT_MULTIPLEXER_CASES),
        |(tiers in proptest::collection::vec(tier_spec_strategy(), 1..=3),
          ops in proptest::collection::vec(mux_op_strategy(), 1..=24))| {
            check_multiplexer_history(&rt, &tiers, &ops)?;
        }
    );
}

#[test]
#[ignore = "extended generated multiplexer exploration; run with --ignored"]
fn extended_multiplexer_lifecycle_matches_independent_content_map() {
    let rt = test_runtime();
    proptest!(
        proptest_config(EXTENDED_MULTIPLEXER_CASES),
        |(tiers in proptest::collection::vec(tier_spec_strategy(), 1..=3),
          ops in proptest::collection::vec(mux_op_strategy(), 1..=36))| {
            check_multiplexer_history(&rt, &tiers, &ops)?;
        }
    );
}

#[test]
fn async_cache_lifecycle_matches_independent_content_map() {
    let rt = test_runtime();
    proptest!(
        proptest_config(DEFAULT_ASYNC_CASES),
        |(cfg in async_config_strategy(),
          ops in proptest::collection::vec(async_op_strategy(), 1..=20))| {
            check_async_cache_history(&rt, &cfg, &ops)?;
        }
    );
}

#[test]
#[ignore = "extended generated async cache exploration; run with --ignored"]
fn extended_async_cache_lifecycle_matches_independent_content_map() {
    let rt = test_runtime();
    proptest!(
        proptest_config(EXTENDED_ASYNC_CASES),
        |(cfg in async_config_strategy(),
          ops in proptest::collection::vec(async_op_strategy(), 1..=32))| {
            check_async_cache_history(&rt, &cfg, &ops)?;
        }
    );
}

#[test]
fn archive_round_trip_preserves_generated_local_fixtures() {
    let rt = test_runtime();
    proptest!(
        proptest_config(DEFAULT_FIXTURE_CASES),
        |(fixture in fixture_strategy())| {
            check_fixture_round_trip(&rt, &fixture)?;
        }
    );
}

#[test]
#[ignore = "extended generated archive fixture exploration; run with --ignored"]
fn extended_archive_round_trip_preserves_generated_local_fixtures() {
    let rt = test_runtime();
    proptest!(
        proptest_config(EXTENDED_FIXTURE_CASES),
        |(fixture in fixture_strategy())| {
            check_fixture_round_trip(&rt, &fixture)?;
        }
    );
}

#[tokio::test]
async fn async_cache_wait_flushes_gated_write_and_exposes_contents() {
    let work = tempdir().unwrap();
    let root = AbsoluteSystemPathBuf::try_from(work.path()).unwrap();
    let src = root.join_component("src");
    let dst = root.join_component("dst");
    std::fs::create_dir_all(src.as_std_path()).unwrap();
    std::fs::create_dir_all(dst.as_std_path()).unwrap();
    let file = AnchoredSystemPathBuf::try_from("out.txt").unwrap();
    std::fs::write(src.resolve(&file).as_std_path(), b"flushed payload").unwrap();

    let store = FaultyMemoryStore::new(
        "gated",
        CacheSource::Local,
        StoreAvailability::ReadWrite,
        BatchMode::Healthy,
    );
    let (gate_tx, mut started_rx) = store.gate_writes();

    let mux = Arc::new(CacheMultiplexer::from_stores(vec![StoreTier::new(
        store.clone(),
        CacheActions::enabled(),
    )]));
    let cache = AsyncCache::from_multiplexer(mux, 1);

    cache
        .put(src, "gated-key".into(), vec![file.clone()], 19, None, None)
        .await
        .unwrap();
    assert_eq!(started_rx.recv().await.as_deref(), Some("gated-key"));

    assert!(
        cache.exists("gated-key").await.unwrap().is_none(),
        "entry must not be visible before the gated write completes"
    );
    assert!(cache.fetch(&dst, "gated-key").await.unwrap().is_none());

    let wait_cache = cache.clone();
    let wait_task = tokio::spawn(async move { wait_cache.wait().await });
    tokio::task::yield_now().await;
    assert!(
        !wait_task.is_finished(),
        "wait() must block until in-flight writes finish"
    );

    gate_tx.send(true).unwrap();
    wait_task.await.unwrap().unwrap();
    store.clear_write_gate();

    let (meta, files) = cache
        .fetch(&dst, "gated-key")
        .await
        .unwrap()
        .expect("entry must be visible after wait()");
    assert_eq!(meta.source, CacheSource::Local);
    assert_eq!(meta.time_saved, 19);
    assert_eq!(files, vec![file.clone()]);
    assert_eq!(
        std::fs::read(dst.resolve(&file).as_std_path()).unwrap(),
        b"flushed payload"
    );

    cache.shutdown().await.unwrap();
}

#[tokio::test]
async fn async_cache_wait_queued_after_shutdown_reports_shutting_down() {
    let work = tempdir().unwrap();
    let root = AbsoluteSystemPathBuf::try_from(work.path()).unwrap();
    let file = AnchoredSystemPathBuf::try_from("out.txt").unwrap();
    std::fs::write(root.resolve(&file).as_std_path(), b"before shutdown").unwrap();

    let store = FaultyMemoryStore::new(
        "gated",
        CacheSource::Local,
        StoreAvailability::ReadWrite,
        BatchMode::Unsupported,
    );
    let (gate_tx, mut started_rx) = store.gate_writes();

    let mux = Arc::new(CacheMultiplexer::from_stores(vec![StoreTier::new(
        store.clone(),
        CacheActions::enabled(),
    )]));
    let cache = AsyncCache::from_multiplexer(mux, 2);

    // Fill both worker permits and park the worker loop on the third write's
    // permit acquisition so Shutdown and Flush both enter the 2-slot queue.
    for key in ["w1", "w2"] {
        cache
            .put(root.clone(), key.into(), vec![file.clone()], 11, None, None)
            .await
            .unwrap();
    }
    let _ = started_rx.recv().await.unwrap();
    let _ = started_rx.recv().await.unwrap();

    cache
        .put(
            root.clone(),
            "w3".into(),
            vec![file.clone()],
            12,
            None,
            None,
        )
        .await
        .unwrap();
    tokio::task::yield_now().await;

    let shutdown_cache = cache.clone();
    let shutdown_task = tokio::spawn(async move { shutdown_cache.shutdown().await });
    tokio::task::yield_now().await;

    let wait_cache = cache.clone();
    let wait_task = tokio::spawn(async move { wait_cache.wait().await });
    tokio::task::yield_now().await;

    gate_tx.send(true).unwrap();
    shutdown_task.await.unwrap().unwrap();
    let wait_result = wait_task.await.unwrap();
    assert!(
        matches!(wait_result, Err(CacheError::CacheShuttingDown)),
        "wait() queued behind shutdown must report CacheShuttingDown, got {wait_result:?}"
    );
    store.clear_write_gate();

    for (key, duration) in [("w1", 11), ("w2", 11), ("w3", 12)] {
        let dst = root.join_components(&["dst", key]);
        std::fs::create_dir_all(dst.as_std_path()).unwrap();
        let (meta, _) = cache
            .fetch(&dst, key)
            .await
            .unwrap()
            .expect("shutdown must drain writes queued before it");
        assert_eq!(meta.time_saved, duration);
        assert_eq!(
            std::fs::read(dst.resolve(&file).as_std_path()).unwrap(),
            b"before shutdown"
        );
    }
}

#[tokio::test]
async fn async_cache_wait_queued_before_shutdown_drains_and_succeeds() {
    let work = tempdir().unwrap();
    let root = AbsoluteSystemPathBuf::try_from(work.path()).unwrap();
    let file = AnchoredSystemPathBuf::try_from("out.txt").unwrap();
    std::fs::write(root.resolve(&file).as_std_path(), b"ordered flush").unwrap();

    let store = FaultyMemoryStore::new(
        "gated",
        CacheSource::Local,
        StoreAvailability::ReadWrite,
        BatchMode::Unsupported,
    );
    let (gate_tx, mut started_rx) = store.gate_writes();

    let mux = Arc::new(CacheMultiplexer::from_stores(vec![StoreTier::new(
        store.clone(),
        CacheActions::enabled(),
    )]));
    let cache = AsyncCache::from_multiplexer(mux, 2);

    cache
        .put(
            root.clone(),
            "ordered".into(),
            vec![file.clone()],
            23,
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(started_rx.recv().await.as_deref(), Some("ordered"));

    let wait_cache = cache.clone();
    let wait_task = tokio::spawn(async move { wait_cache.wait().await });
    tokio::task::yield_now().await;

    let shutdown_cache = cache.clone();
    let shutdown_task = tokio::spawn(async move { shutdown_cache.shutdown().await });
    tokio::task::yield_now().await;

    gate_tx.send(true).unwrap();
    wait_task.await.unwrap().unwrap();
    shutdown_task.await.unwrap().unwrap();
    store.clear_write_gate();

    let dst = root.join_component("dst");
    std::fs::create_dir_all(dst.as_std_path()).unwrap();
    let (meta, _) = cache
        .fetch(&dst, "ordered")
        .await
        .unwrap()
        .expect("entry written before wait and shutdown");
    assert_eq!(meta.time_saved, 23);
    assert_eq!(
        std::fs::read(dst.resolve(&file).as_std_path()).unwrap(),
        b"ordered flush"
    );
}

#[tokio::test]
async fn async_cache_remapped_round_trip_and_backfill_preserve_contents() {
    let work = tempdir().unwrap();
    let root = AbsoluteSystemPathBuf::try_from(work.path()).unwrap();
    let src = root.join_component("src");
    let dst = root.join_component("dst");
    std::fs::create_dir_all(src.as_std_path()).unwrap();
    std::fs::create_dir_all(dst.as_std_path()).unwrap();

    let local_log = AnchoredSystemPathBuf::try_from("apps/web/.turbo/task.log").unwrap();
    let archive_log = AnchoredSystemPathBuf::try_from(".turbo/task.log").unwrap();
    let out_file = AnchoredSystemPathBuf::try_from("apps/web/dist/app.js").unwrap();
    for (rel, body) in [
        (&local_log, b"remapped log output".as_slice()),
        (&out_file, b"console.log('ok');".as_slice()),
    ] {
        let full = src.resolve(rel);
        std::fs::create_dir_all(full.parent().unwrap().as_std_path()).unwrap();
        std::fs::write(full.as_std_path(), body).unwrap();
    }

    let remap = ArchivePathRemap::single(local_log.clone(), archive_log).unwrap();
    let fs_cache = Arc::new(FSCache::new(".turbo/cache".into(), &root, None).unwrap());
    let remote = FaultyMemoryStore::new(
        "remote",
        CacheSource::Remote,
        StoreAvailability::ReadWrite,
        BatchMode::Healthy,
    );
    let mux = Arc::new(CacheMultiplexer::from_stores(vec![
        StoreTier::new(fs_cache.clone(), CacheActions::enabled()),
        StoreTier::new(remote, CacheActions::enabled()),
    ]));
    let cache = AsyncCache::from_multiplexer(mux, 1);

    cache
        .put_with_remap(
            src,
            "remapped-key".into(),
            vec![local_log.clone(), out_file.clone()],
            remap.clone(),
            31,
            Some("remap-sha".into()),
            None,
        )
        .await
        .unwrap();
    cache.wait().await.unwrap();

    let local_paths = EntryPaths::new(fs_cache.cache_directory(), "remapped-key");
    std::fs::remove_file(local_paths.archive().as_std_path()).unwrap();
    let _ = std::fs::remove_file(local_paths.manifest().as_std_path());

    let (meta, files) = cache
        .fetch_with_remap(&dst, "remapped-key", &remap)
        .await
        .unwrap()
        .expect("remote hit with remap");
    assert_eq!(meta.source, CacheSource::Remote);
    assert_eq!(meta.sha.as_deref(), Some("remap-sha"));
    assert_eq!(
        files
            .iter()
            .map(|p| p.to_unix().into_inner())
            .collect::<BTreeSet<_>>(),
        BTreeSet::from([
            "apps/web/.turbo/task.log".to_owned(),
            "apps/web/dist/app.js".to_owned(),
        ])
    );
    assert_eq!(
        std::fs::read(dst.resolve(&local_log).as_std_path()).unwrap(),
        b"remapped log output"
    );
    assert_eq!(
        std::fs::read(dst.resolve(&out_file).as_std_path()).unwrap(),
        b"console.log('ok');"
    );

    let dst2 = root.join_component("dst2");
    std::fs::create_dir_all(dst2.as_std_path()).unwrap();
    let (local_meta, _) = cache
        .fetch_with_remap(&dst2, "remapped-key", &remap)
        .await
        .unwrap()
        .expect("backfilled local hit with remap");
    assert_eq!(local_meta.source, CacheSource::Local);
    assert_eq!(local_meta.sha.as_deref(), Some("remap-sha"));
    assert_eq!(
        std::fs::read(dst2.resolve(&local_log).as_std_path()).unwrap(),
        b"remapped log output"
    );
    assert_eq!(
        std::fs::read(dst2.resolve(&out_file).as_std_path()).unwrap(),
        b"console.log('ok');"
    );

    cache.shutdown().await.unwrap();
}

#[tokio::test]
async fn batch_exists_skips_fallback_when_tier_disables_during_batch() {
    let work = tempdir().unwrap();
    let root = AbsoluteSystemPathBuf::try_from(work.path()).unwrap();
    let file = AnchoredSystemPathBuf::try_from("out.txt").unwrap();
    std::fs::write(root.resolve(&file).as_std_path(), b"batch payload").unwrap();

    let disabling = FaultyMemoryStore::new(
        "disabling",
        CacheSource::Remote,
        StoreAvailability::ReadWrite,
        BatchMode::Healthy,
    );
    let backup = FaultyMemoryStore::new(
        "backup",
        CacheSource::Remote,
        StoreAvailability::ReadWrite,
        BatchMode::OmitAlternate,
    );
    let mux = CacheMultiplexer::from_stores(vec![
        StoreTier::new(disabling.clone(), CacheActions::enabled()),
        StoreTier::new(backup.clone(), CacheActions::enabled()),
    ]);

    mux.put(&root, "k0", std::slice::from_ref(&file), 10, None, None)
        .await
        .unwrap();
    mux.put(&root, "k1", std::slice::from_ref(&file), 20, None, None)
        .await
        .unwrap();

    disabling.set_disable_after_batch(true);
    let hits = mux.batch_exists(&["k0".into(), "k1".into()]).await;
    assert_eq!(disabling.availability(), StoreAvailability::Disabled);
    assert_eq!(hits[0].as_ref().map(|h| h.time_saved), Some(10));
    assert_eq!(hits[1].as_ref().map(|h| h.time_saved), Some(20));
}

#[tokio::test]
async fn async_cache_dry_run_exists_matches_content_map_across_batch_and_fallback() {
    let work = tempdir().unwrap();
    let root = AbsoluteSystemPathBuf::try_from(work.path()).unwrap();
    let file = AnchoredSystemPathBuf::try_from("out.txt").unwrap();
    std::fs::write(root.resolve(&file).as_std_path(), b"dry-run payload").unwrap();

    let local = Arc::new(FSCache::new(".turbo/cache".into(), &root, None).unwrap());
    let remote = FaultyMemoryStore::new(
        "remote",
        CacheSource::Remote,
        StoreAvailability::ReadWrite,
        BatchMode::OmitAlternate,
    );
    let mux = Arc::new(CacheMultiplexer::from_stores(vec![
        StoreTier::new(local.clone(), CacheActions::enabled()),
        StoreTier::new(remote.clone(), CacheActions::enabled()),
    ]));
    let cache = AsyncCache::from_multiplexer(mux, 1);

    cache
        .put(
            root.clone(),
            "k-local".into(),
            vec![file.clone()],
            15,
            Some("sha-l".into()),
            None,
        )
        .await
        .unwrap();
    cache
        .put(
            root.clone(),
            "k-remote".into(),
            vec![file.clone()],
            25,
            Some("sha-r".into()),
            None,
        )
        .await
        .unwrap();
    cache.wait().await.unwrap();

    let local_remote_paths = EntryPaths::new(local.cache_directory(), "k-remote");
    std::fs::remove_file(local_remote_paths.archive().as_std_path()).unwrap();

    let (hit_local, hit_remote, miss) = tokio::join!(
        cache.dry_run_exists("k-local"),
        cache.dry_run_exists("k-remote"),
        cache.dry_run_exists("k-missing"),
    );
    assert_eq!(
        hit_local.unwrap(),
        Some(CacheHitMetadata {
            source: CacheSource::Local,
            time_saved: 15,
            sha: Some("sha-l".into()),
            dirty_hash: None,
        })
    );
    assert_eq!(
        hit_remote.unwrap(),
        Some(CacheHitMetadata {
            source: CacheSource::Remote,
            time_saved: 25,
            sha: Some("sha-r".into()),
            dirty_hash: None,
        })
    );
    assert_eq!(miss.unwrap(), None);

    cache.shutdown().await.unwrap();
    remote.set_availability(StoreAvailability::Disabled);
    assert_eq!(
        cache
            .dry_run_exists("k-local")
            .await
            .unwrap()
            .unwrap()
            .source,
        CacheSource::Local
    );
    assert_eq!(cache.dry_run_exists("k-remote").await.unwrap(), None);
}

#[tokio::test]
async fn fs_cache_restore_does_not_reuse_manifest_across_anchors() {
    let work = tempdir().unwrap();
    let root = AbsoluteSystemPathBuf::try_from(work.path()).unwrap();
    let src = root.join_component("src");
    let first_dst = root.join_component("first_dst");
    let second_dst = root.join_component("second_dst");
    for dir in [&src, &first_dst, &second_dst] {
        std::fs::create_dir_all(dir.as_std_path()).unwrap();
    }

    let file = AnchoredSystemPathBuf::try_from("out.txt").unwrap();
    let other_file = AnchoredSystemPathBuf::try_from("other.txt").unwrap();
    let cached_bytes = b"expected-cached-bytes";
    let stale_bytes = b"conflicting-old-bytes";
    assert_eq!(cached_bytes.len(), stale_bytes.len());
    std::fs::write(src.resolve(&file).as_std_path(), cached_bytes).unwrap();
    std::fs::write(src.resolve(&other_file).as_std_path(), b"second-file").unwrap();

    let fs_cache = Arc::new(FSCache::new(".turbo/cache".into(), &root, None).unwrap());
    let mux = Arc::new(CacheMultiplexer::from_stores(vec![StoreTier::new(
        fs_cache,
        CacheActions::enabled(),
    )]));
    let cache = AsyncCache::from_multiplexer(mux, 1);

    cache
        .put(
            src,
            "shared-key".into(),
            vec![file.clone(), other_file.clone()],
            42,
            None,
            None,
        )
        .await
        .unwrap();
    cache.wait().await.unwrap();

    cache
        .fetch(&first_dst, "shared-key")
        .await
        .unwrap()
        .expect("first anchor hit");
    assert_eq!(
        std::fs::read(first_dst.resolve(&file).as_std_path()).unwrap(),
        cached_bytes
    );

    let second_file = second_dst.resolve(&file);
    std::fs::write(second_file.as_std_path(), stale_bytes).unwrap();
    let first_mtime = filetime::FileTime::from_last_modification_time(
        &std::fs::metadata(first_dst.resolve(&file).as_std_path()).unwrap(),
    );
    filetime::set_file_mtime(second_file.as_std_path(), first_mtime).unwrap();

    cache
        .fetch(&second_dst, "shared-key")
        .await
        .unwrap()
        .expect("second anchor partial-mismatch hit");
    assert_eq!(
        std::fs::read(second_file.as_std_path()).unwrap(),
        cached_bytes,
        "manifest recorded for first_dst must not skip per-file restore into second_dst"
    );

    let third_dst = root.join_component("third_dst");
    std::fs::create_dir_all(third_dst.as_std_path()).unwrap();
    let third_file = third_dst.resolve(&file);
    let third_other = third_dst.resolve(&other_file);
    std::fs::write(third_file.as_std_path(), stale_bytes).unwrap();
    std::fs::write(third_other.as_std_path(), b"stale-other").unwrap();
    filetime::set_file_mtime(
        third_file.as_std_path(),
        filetime::FileTime::from_last_modification_time(
            &std::fs::metadata(second_file.as_std_path()).unwrap(),
        ),
    )
    .unwrap();
    filetime::set_file_mtime(
        third_other.as_std_path(),
        filetime::FileTime::from_last_modification_time(
            &std::fs::metadata(second_dst.resolve(&other_file).as_std_path()).unwrap(),
        ),
    )
    .unwrap();

    cache
        .fetch(&third_dst, "shared-key")
        .await
        .unwrap()
        .expect("third anchor full-metadata-collision hit");
    assert_eq!(
        std::fs::read(third_file.as_std_path()).unwrap(),
        cached_bytes,
        "manifest recorded for second_dst must not fast-path skip restoring into third_dst"
    );
    assert_eq!(
        std::fs::read(third_other.as_std_path()).unwrap(),
        b"second-file"
    );
    cache.shutdown().await.unwrap();
}
