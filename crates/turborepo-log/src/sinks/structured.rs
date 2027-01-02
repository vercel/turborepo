use std::{
    borrow::Cow,
    fs::{File, OpenOptions},
    io::{Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::{
        Mutex,
        mpsc::{self, Receiver, SyncSender},
    },
    thread::JoinHandle,
    time::SystemTime,
};

use serde::Serialize;

use crate::{
    LogEvent,
    event::{Level, OutputChannel, strip_control_chars},
    sink::LogSink,
};

/// A structured log entry matching the spec's JSON schema.
///
/// Every entry has the same shape regardless of whether it originated
/// from turbo itself or a child process.
#[derive(Debug, Clone, Serialize)]
pub struct StructuredLogEntry {
    source: String,
    level: String,
    timestamp: u64,
    text: String,
}

fn epoch_millis_now() -> u64 {
    let millis = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    u64::try_from(millis).unwrap_or(u64::MAX)
}

impl StructuredLogEntry {
    fn from_log_event(event: &LogEvent) -> Self {
        let source = "turbo".to_owned();
        let level = match event.level() {
            Level::Info => "info",
            Level::Warn => "warn",
            Level::Error => "error",
        }
        .to_owned();
        let millis = event
            .timestamp()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        let timestamp = u64::try_from(millis).unwrap_or(u64::MAX);
        let raw = event.message();
        let text = match strip_control_chars(raw, true) {
            Cow::Borrowed(s) => s.to_owned(),
            Cow::Owned(s) => s,
        };

        Self {
            source,
            level,
            timestamp,
            text,
        }
    }

    fn from_task_output(task: &str, channel: OutputChannel, text: String) -> Self {
        let level = match channel {
            OutputChannel::Stdout => "stdout",
            OutputChannel::Stderr => "stderr",
        }
        .to_owned();

        Self {
            source: task.to_owned(),
            level,
            timestamp: epoch_millis_now(),
            text,
        }
    }
}

/// Writes a valid JSON array to a file, kept valid at all times.
///
/// Uses a raw `File` (no BufWriter) because we batch writes in memory
/// before issuing a single `write_all` per batch. The file always ends
/// with `\n]\n` so it is parseable JSON even if the process is killed.
#[derive(Debug)]
struct JsonArrayFile {
    file: File,
    has_entries: bool,
}

impl JsonArrayFile {
    fn create(path: &Path) -> std::io::Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }

        let mut opts = OpenOptions::new();
        opts.write(true).create(true);

        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
            opts.custom_flags(libc::O_NOFOLLOW);
        }

        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;

            use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;

            opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
        }

        let mut file = opts
            .open(path)
            .map_err(|error| map_open_error(path, error))?;
        if file.metadata()?.file_type().is_symlink() {
            return Err(symlink_error(path));
        }

        file.set_len(0)?;
        file.seek(SeekFrom::Start(0))?;
        file.write_all(b"[\n]\n")?;

        Ok(Self {
            file,
            has_entries: false,
        })
    }

    /// Write a batch of pre-serialized JSON strings to the file.
    ///
    /// Performs one seek and one `write_all` per batch instead of
    /// per-entry, reducing syscalls under high concurrency.
    fn write_batch(&mut self, entries: &[String]) -> std::io::Result<()> {
        if entries.is_empty() {
            return Ok(());
        }

        let mut buf = Vec::with_capacity(entries.iter().map(|e| e.len() + 2).sum());
        for json in entries {
            if self.has_entries {
                buf.extend_from_slice(b",\n");
            }
            buf.extend_from_slice(json.as_bytes());
            self.has_entries = true;
        }
        buf.extend_from_slice(b"\n]\n");

        self.file.seek(SeekFrom::End(-2))?;
        self.file.write_all(&buf)?;

        Ok(())
    }
}

fn symlink_error(path: &Path) -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        format!(
            "refusing to write structured log to symlink: {}",
            path.display()
        ),
    )
}

fn map_open_error(path: &Path, error: std::io::Error) -> std::io::Error {
    #[cfg(not(unix))]
    let _ = path;
    #[cfg(unix)]
    {
        if error.raw_os_error() == Some(libc::ELOOP) {
            return symlink_error(path);
        }
    }

    error
}

enum WriterMsg {
    Entry(String),
    Flush(SyncSender<()>),
    Shutdown,
}

/// Background thread that owns all I/O resources and processes
/// entries in batches.
struct WriterThread {
    file: Option<JsonArrayFile>,
    terminal_writer: Option<Box<dyn Write + Send>>,
    receiver: Receiver<WriterMsg>,
    first_file_error_logged: bool,
}

impl WriterThread {
    fn run(mut self) {
        loop {
            match self.receiver.recv() {
                Ok(WriterMsg::Entry(json)) => {
                    let mut batch = vec![json];
                    loop {
                        match self.receiver.try_recv() {
                            Ok(WriterMsg::Entry(j)) => batch.push(j),
                            Ok(WriterMsg::Flush(resp)) => {
                                self.write_batch(&batch);
                                batch.clear();
                                let _ = resp.send(());
                            }
                            Ok(WriterMsg::Shutdown) => {
                                self.write_batch(&batch);
                                return;
                            }
                            Err(mpsc::TryRecvError::Empty) => break,
                            Err(mpsc::TryRecvError::Disconnected) => {
                                self.write_batch(&batch);
                                return;
                            }
                        }
                    }
                    self.write_batch(&batch);
                }
                Ok(WriterMsg::Flush(resp)) => {
                    let _ = resp.send(());
                }
                Ok(WriterMsg::Shutdown) | Err(_) => return,
            }
        }
    }

    fn write_batch(&mut self, batch: &[String]) {
        if batch.is_empty() {
            return;
        }

        if let Some(ref mut file) = self.file
            && let Err(e) = file.write_batch(batch)
            && !self.first_file_error_logged
        {
            turborepo_stdio::stderrln!(
                "turbo: structured log file write failed ({} entries dropped): {e}",
                batch.len()
            );
            self.first_file_error_logged = true;
        }

        if let Some(ref mut writer) = self.terminal_writer {
            for json in batch {
                if writeln!(writer, "{json}").is_err() {
                    break;
                }
            }
            let _ = writer.flush();
        }
    }
}

/// Strips ANSI codes from task output bytes and returns clean text.
///
/// Handles non-UTF-8 gracefully via lossy conversion.
fn clean_task_text(bytes: &[u8]) -> String {
    let lossy = String::from_utf8_lossy(bytes);
    match strip_control_chars(&lossy, true) {
        Cow::Borrowed(s) => s.to_owned(),
        Cow::Owned(s) => s,
    }
}

/// Converts raw task output bytes into pre-serialized JSON strings,
/// one per non-empty line.
fn serialize_task_lines(task: &str, channel: OutputChannel, bytes: &[u8]) -> Vec<String> {
    let text = clean_task_text(bytes);
    if text.is_empty() {
        return Vec::new();
    }
    text.split('\n')
        .filter(|line| !line.is_empty())
        .filter_map(|line| {
            let entry = StructuredLogEntry::from_task_output(task, channel, line.to_owned());
            serde_json::to_string(&entry).ok()
        })
        .collect()
}

/// `LogSink` implementation for structured logging.
///
/// Serializes entries on the calling thread and sends the pre-serialized
/// JSON through a bounded channel to a dedicated writer thread. This
/// decouples task execution latency from file/terminal I/O latency.
pub struct StructuredLogSink {
    sender: SyncSender<WriterMsg>,
    writer_handle: Mutex<Option<JoinHandle<()>>>,
}

impl StructuredLogSink {
    /// Create a builder to configure the sink.
    pub fn builder() -> StructuredLogSinkBuilder {
        StructuredLogSinkBuilder {
            file_path: None,
            terminal: false,
        }
    }

    /// Create a [`StructuredTaskWriter`] for piping raw task output
    /// into the structured log.
    pub fn task_writer(
        &self,
        task_name: impl Into<String>,
        channel: OutputChannel,
    ) -> StructuredTaskWriter {
        StructuredTaskWriter {
            sender: self.sender.clone(),
            task_name: task_name.into(),
            channel,
        }
    }
}

impl LogSink for StructuredLogSink {
    fn emit(&self, event: &LogEvent) {
        let entry = StructuredLogEntry::from_log_event(event);
        if let Ok(json) = serde_json::to_string(&entry) {
            let _ = self.sender.send(WriterMsg::Entry(json));
        }
    }

    fn task_output(&self, task: &str, channel: OutputChannel, bytes: &[u8]) {
        for json in serialize_task_lines(task, channel, bytes) {
            let _ = self.sender.send(WriterMsg::Entry(json));
        }
    }

    fn flush(&self) {
        let (tx, rx) = mpsc::sync_channel(1);
        if self.sender.send(WriterMsg::Flush(tx)).is_ok() {
            let _ = rx.recv_timeout(std::time::Duration::from_secs(5));
        }
    }
}

impl Drop for StructuredLogSink {
    fn drop(&mut self) {
        let _ = self.sender.send(WriterMsg::Shutdown);
        if let Ok(mut guard) = self.writer_handle.lock()
            && let Some(handle) = guard.take()
        {
            let _ = handle.join();
        }
    }
}

/// Builder for [`StructuredLogSink`].
pub struct StructuredLogSinkBuilder {
    file_path: Option<PathBuf>,
    terminal: bool,
}

impl StructuredLogSinkBuilder {
    /// Enable JSON array file output at the given path.
    pub fn file_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.file_path = Some(path.into());
        self
    }

    /// Enable NDJSON output on stdout.
    pub fn terminal(mut self, enabled: bool) -> Self {
        self.terminal = enabled;
        self
    }

    /// Build the sink. Returns `Err` if the file path is set but
    /// cannot be created.
    pub fn build(self) -> std::io::Result<StructuredLogSink> {
        self.build_internal(Box::new(turborepo_stdio::stdout()))
    }

    /// Build the sink using a custom writer for terminal output
    /// (useful for testing).
    pub fn build_with_writer<W: Write + Send + 'static>(
        self,
        writer: W,
    ) -> std::io::Result<StructuredLogSink> {
        self.build_internal(Box::new(writer))
    }

    fn build_internal(self, stdout: Box<dyn Write + Send>) -> std::io::Result<StructuredLogSink> {
        let file = match self.file_path {
            Some(path) => Some(JsonArrayFile::create(&path)?),
            None => None,
        };

        let terminal_writer = if self.terminal { Some(stdout) } else { None };

        let (sender, receiver) = mpsc::sync_channel(4096);

        let writer = WriterThread {
            file,
            terminal_writer,
            receiver,
            first_file_error_logged: false,
        };

        let handle = std::thread::Builder::new()
            .name("structured-log-writer".into())
            .spawn(move || writer.run())
            .map_err(std::io::Error::other)?;

        Ok(StructuredLogSink {
            sender,
            writer_handle: Mutex::new(Some(handle)),
        })
    }
}

/// A `Write` adapter that converts raw task output bytes into structured
/// log entries and sends them through the channel.
///
/// Used as a tee alongside the normal output pipeline so the structured
/// log receives all task output regardless of per-task `outputLogs`.
pub struct StructuredTaskWriter {
    sender: SyncSender<WriterMsg>,
    task_name: String,
    channel: OutputChannel,
}

impl Write for StructuredTaskWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        for json in serialize_task_lines(&self.task_name, self.channel, buf) {
            let _ = self.sender.send(WriterMsg::Entry(json));
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// A writer that duplicates all writes to two underlying writers.
pub struct TeeWriter<A, B> {
    primary: A,
    secondary: B,
}

impl<A, B> TeeWriter<A, B> {
    /// Create a tee that writes to both `primary` and `secondary`.
    pub fn new(primary: A, secondary: B) -> Self {
        Self { primary, secondary }
    }
}

impl<A: Write, B: Write> Write for TeeWriter<A, B> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.primary.write(buf)?;
        let _ = self.secondary.write_all(&buf[..n]);
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.primary.flush()?;
        let _ = self.secondary.flush();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::{sync::Arc, time::Duration};

    use super::*;
    use crate::{Logger, Source, Subsystem};

    #[test]
    fn emits_spec_log_and_task_records_to_file_and_terminal() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("structured.json");
        let term_output = Arc::new(std::sync::Mutex::new(Vec::<u8>::new()));

        let sink = StructuredLogSink::builder()
            .file_path(&path)
            .terminal(true)
            .build_with_writer(VecWriter(term_output.clone()))
            .unwrap();

        let initial: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(initial, serde_json::json!([]));

        let ts0 = SystemTime::UNIX_EPOCH + Duration::from_millis(1_710_345_600_000);
        let ts1 = SystemTime::UNIX_EPOCH + Duration::from_millis(1_710_345_600_001);
        let ts2 = SystemTime::UNIX_EPOCH + Duration::from_millis(1_710_345_600_002);
        sink.emit(&LogEvent::with_timestamp(
            Level::Info,
            Source::turbo(Subsystem::Run),
            "starting run",
            ts0,
        ));
        sink.emit(&LogEvent::with_timestamp(
            Level::Warn,
            Source::turbo(Subsystem::Cache),
            "cache miss",
            ts1,
        ));
        sink.emit(&LogEvent::with_timestamp(
            Level::Error,
            Source::turbo(Subsystem::Scm),
            "scm failure",
            ts2,
        ));
        sink.flush();

        let mid_file: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(mid_file.as_array().unwrap().len(), 3);

        sink.task_output(
            "@scope/web#build",
            OutputChannel::Stdout,
            b"\x1b[32mbuilt ok\x1b[0m\n",
        );

        let mut primary = Vec::new();
        {
            let mut tee = TeeWriter::new(
                &mut primary,
                sink.task_writer("api#test", OutputChannel::Stderr),
            );
            tee.write_all(b"\x1b[31mFAIL: test_foo\x1b[0m\n").unwrap();
            tee.flush().unwrap();
        }
        assert_eq!(primary, b"\x1b[31mFAIL: test_foo\x1b[0m\n");
        sink.flush();

        let file_entries: Vec<serde_json::Value> =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let term_text = String::from_utf8(term_output.lock().unwrap().clone()).unwrap();
        let term_entries: Vec<serde_json::Value> = term_text
            .trim()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();

        assert_eq!(file_entries, term_entries);
        assert_eq!(file_entries.len(), 5);
        for entry in &file_entries {
            let obj = entry.as_object().unwrap();
            assert_eq!(obj.len(), 4, "expected 4-key spec shape: {entry}");
            assert!(obj["timestamp"].as_u64().unwrap() > 0);
        }

        assert_eq!(
            file_entries[0],
            serde_json::json!({
                "source": "turbo",
                "level": "info",
                "timestamp": 1_710_345_600_000u64,
                "text": "starting run",
            })
        );
        assert_eq!(
            file_entries[1],
            serde_json::json!({
                "source": "turbo",
                "level": "warn",
                "timestamp": 1_710_345_600_001u64,
                "text": "cache miss",
            })
        );
        assert_eq!(
            file_entries[2],
            serde_json::json!({
                "source": "turbo",
                "level": "error",
                "timestamp": 1_710_345_600_002u64,
                "text": "scm failure",
            })
        );

        assert_eq!(file_entries[3]["source"], "@scope/web#build");
        assert_eq!(file_entries[3]["level"], "stdout");
        assert_eq!(file_entries[3]["text"], "built ok");

        assert_eq!(file_entries[4]["source"], "api#test");
        assert_eq!(file_entries[4]["level"], "stderr");
        assert_eq!(file_entries[4]["text"], "FAIL: test_foo");
    }

    #[test]
    fn escapes_json_strips_ansi_and_omits_log_fields_in_emitted_records() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("escaped.json");
        let term_output = Arc::new(std::sync::Mutex::new(Vec::<u8>::new()));

        let sink = Arc::new(
            StructuredLogSink::builder()
                .file_path(&path)
                .terminal(true)
                .build_with_writer(VecWriter(term_output.clone()))
                .unwrap(),
        );
        let logger = Arc::new(Logger::new(vec![Box::new(Arc::clone(&sink))]));

        logger
            .handle(Source::turbo(Subsystem::Cache))
            .warn("\x1b[32m\"quoted\" \\ path\x1b[0m\nline\x1b]0;title\x07\u{9b}2J\x7F2")
            .field("api_key", "synthetic-structured-secret")
            .field_redacted("token")
            .emit();
        sink.task_output(
            "@scope/web#build",
            OutputChannel::Stdout,
            b"\x1b[32m\"raw\" \\ \xff\xfe\x1b[0m\n",
        );
        sink.flush();

        let raw_file = std::fs::read_to_string(&path).unwrap();
        let raw_term = String::from_utf8(term_output.lock().unwrap().clone()).unwrap();
        for raw in [&raw_file, &raw_term] {
            assert!(!raw.contains("synthetic-structured-secret"));
            assert!(!raw.contains("api_key"));
            assert!(!raw.contains('\x1b'));
        }

        let entries: Vec<serde_json::Value> = serde_json::from_str(&raw_file).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0]["source"], "turbo");
        assert_eq!(entries[0]["level"], "warn");
        assert_eq!(entries[0]["text"], "\"quoted\" \\ path\nline2");

        assert_eq!(entries[1]["source"], "@scope/web#build");
        assert_eq!(entries[1]["level"], "stdout");
        assert_eq!(entries[1]["text"], "\"raw\" \\ \u{FFFD}\u{FFFD}");
    }

    #[test]
    fn task_output_splits_lines_and_skips_empty_chunks() {
        let output = Arc::new(std::sync::Mutex::new(Vec::<u8>::new()));
        let sink = StructuredLogSink::builder()
            .terminal(true)
            .build_with_writer(VecWriter(output.clone()))
            .unwrap();

        sink.task_output("web#build", OutputChannel::Stdout, b"");
        sink.task_output("web#build", OutputChannel::Stdout, b"\n");
        sink.task_output(
            "web#build",
            OutputChannel::Stdout,
            b"line one\n\nline two\n",
        );
        sink.flush();

        let text = String::from_utf8(output.lock().unwrap().clone()).unwrap();
        let lines: Vec<serde_json::Value> = text
            .trim()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["text"], "line one");
        assert_eq!(lines[1]["text"], "line two");
    }

    #[test]
    fn file_sink_creates_parents_and_truncates_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("nested").join("dir").join("test.json");
        let _sink = StructuredLogSink::builder()
            .file_path(&nested)
            .build()
            .unwrap();
        assert_eq!(std::fs::read_to_string(&nested).unwrap(), "[\n]\n");

        let existing = dir.path().join("existing.json");
        std::fs::write(&existing, r#"[{"stale":true}]"#).unwrap();
        let _sink = StructuredLogSink::builder()
            .file_path(&existing)
            .build()
            .unwrap();
        assert_eq!(std::fs::read_to_string(&existing).unwrap(), "[\n]\n");
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn file_sink_rejects_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("real.json");
        std::fs::write(&target, "do not overwrite").unwrap();
        let link = dir.path().join("link.json");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&target, &link).unwrap();
        #[cfg(windows)]
        std::os::windows::fs::symlink_file(&target, &link).unwrap();

        let err = StructuredLogSink::builder()
            .file_path(&link)
            .build()
            .err()
            .expect("symlink must be rejected");
        assert!(err.to_string().contains("symlink"));
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            "do not overwrite"
        );
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn file_sink_rejects_dangling_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("missing.json");
        let link = dir.path().join("link.json");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&target, &link).unwrap();
        #[cfg(windows)]
        std::os::windows::fs::symlink_file(&target, &link).unwrap();

        let err = StructuredLogSink::builder()
            .file_path(&link)
            .build()
            .err()
            .expect("dangling symlink must be rejected");
        assert!(err.to_string().contains("symlink"));
        assert!(!target.exists());
        assert!(link.symlink_metadata().unwrap().file_type().is_symlink());
    }

    #[cfg(unix)]
    #[test]
    fn file_sink_permissions_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secure.json");
        let _sink = StructuredLogSink::builder()
            .file_path(&path)
            .build()
            .unwrap();
        let perms = std::fs::metadata(&path).unwrap().permissions();
        assert_eq!(perms.mode() & 0o777, 0o600);
    }

    /// Helper writer that appends to a shared Vec.
    #[derive(Clone)]
    struct VecWriter(Arc<std::sync::Mutex<Vec<u8>>>);

    impl Write for VecWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
}
