use std::{
    io::{BufWriter, Write},
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

use crate::{
    event::{LogEvent, strip_control_chars},
    sink::LogSink,
};

/// Writes log events as newline-delimited JSON to a writer.
///
/// Each line is a complete JSON object representing one event. Suitable
/// for daemon logs, `--log-file` output, and machine-readable log archives.
///
/// The writer is wrapped in a [`BufWriter`] internally — pass an
/// unbuffered writer (e.g., `File`, `Vec<u8>`).
///
/// # Size limiting
///
/// Use [`with_max_bytes`](Self::with_max_bytes) to cap output size.
/// Without a limit, the sink writes until the underlying writer fails.
/// For long-running processes (e.g., `turbo daemon`), the caller is
/// responsible for rotation — either by setting a max size, providing
/// a writer that handles rotation, or by periodically recreating the
/// sink.
pub struct FileSink<W: Write + Send + 'static> {
    writer: Mutex<BufWriter<W>>,
    dropped: AtomicU64,
    bytes_written: AtomicU64,
    max_bytes: Option<u64>,
}

impl<W: Write + Send + 'static> FileSink<W> {
    /// Create a new file sink writing to the given destination.
    #[must_use]
    pub fn new(writer: W) -> Self {
        Self {
            writer: Mutex::new(BufWriter::new(writer)),
            dropped: AtomicU64::new(0),
            bytes_written: AtomicU64::new(0),
            max_bytes: None,
        }
    }

    /// Create a file sink with a maximum output size in bytes.
    ///
    /// Once the limit is reached, subsequent events are dropped and
    /// counted via [`dropped_count`](Self::dropped_count). The check
    /// is performed under the internal lock so concurrent writers
    /// cannot overshoot by more than one event.
    #[must_use]
    pub fn with_max_bytes(writer: W, max_bytes: u64) -> Self {
        Self {
            writer: Mutex::new(BufWriter::new(writer)),
            dropped: AtomicU64::new(0),
            bytes_written: AtomicU64::new(0),
            max_bytes: Some(max_bytes),
        }
    }

    /// Number of events that failed to write (serialization errors,
    /// I/O errors, or size limit exceeded).
    pub fn dropped_count(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// Approximate number of bytes written so far.
    pub fn bytes_written(&self) -> u64 {
        self.bytes_written.load(Ordering::Relaxed)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BufWriter<W>> {
        self.writer.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl<W: Write + Send + 'static> LogSink for FileSink<W> {
    fn emit(&self, event: &LogEvent) {
        let clean_event;
        let event = if event.message().bytes().any(|b| b == 0x1B) {
            let mut cloned = event.clone();
            let stripped = strip_control_chars(&cloned.message, true);
            cloned.message = stripped.into_owned();
            clean_event = cloned;
            &clean_event
        } else {
            event
        };

        let json = match serde_json::to_string(event) {
            Ok(j) => j,
            Err(_) => {
                self.dropped.fetch_add(1, Ordering::Relaxed);
                return;
            }
        };

        let event_bytes = json.len() as u64 + 1;

        let mut writer = self.lock();

        if let Some(max) = self.max_bytes
            && self.bytes_written.load(Ordering::Relaxed) + event_bytes > max
        {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return;
        }

        if writeln!(writer, "{json}").is_err() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        } else {
            self.bytes_written.fetch_add(event_bytes, Ordering::Relaxed);
        }
    }

    fn flush(&self) {
        let mut writer = self.lock();
        let _ = writer.flush();
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::Arc,
        time::{Duration, SystemTime},
    };

    use super::*;
    use crate::{
        Logger,
        event::{Level, Scalar, Source, Subsystem},
    };

    #[derive(Clone, Default)]
    struct SharedBuf(Arc<Mutex<Vec<u8>>>);

    impl SharedBuf {
        fn text(&self) -> String {
            String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
        }
    }

    impl Write for SharedBuf {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn writes_escaped_jsonl_with_task_association_and_redacted_secrets() {
        let buf = SharedBuf::default();
        let sink = Arc::new(FileSink::new(buf.clone()));
        assert_eq!(sink.dropped_count(), 0);
        assert_eq!(sink.bytes_written(), 0);

        let logger = Arc::new(Logger::new(vec![Box::new(Arc::clone(&sink))]));

        let ts = SystemTime::UNIX_EPOCH + Duration::from_millis(1_710_345_600_000);
        logger.emit(&LogEvent::with_timestamp(
            Level::Warn,
            Source::turbo(Subsystem::Cache),
            "\x1b[32m\"quoted\" \\ path\nline2\x1b[0m",
            ts,
        ));
        logger
            .handle(Source::task("@scope/web#build"))
            .info("started task")
            .field("hash", "hash-sentinel")
            .field("duration_ms", 42i64)
            .field("escaped", "a\"b\\c")
            .field("list", vec![Scalar::from("ok"), Scalar::Redacted])
            .field_redacted("authorization")
            .emit();
        logger
            .handle(Source::turbo(Subsystem::Scm))
            .error("scm failure")
            .emit();
        logger.flush();

        let output = buf.text();
        assert_eq!(sink.dropped_count(), 0);
        assert_eq!(sink.bytes_written(), output.len() as u64);
        assert!(!output.contains('\x1b'));

        let lines: Vec<serde_json::Value> = output
            .trim()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines.len(), 3);

        assert_eq!(lines[0]["level"], "WARN");
        assert_eq!(lines[0]["source"], serde_json::json!({ "Turbo": "cache" }));
        assert_eq!(lines[0]["timestamp"], 1_710_345_600_000u64);
        assert_eq!(lines[0]["message"], "\"quoted\" \\ path\nline2");
        assert!(lines[0].get("fields").is_none());

        assert_eq!(lines[1]["level"], "INFO");
        assert_eq!(
            lines[1]["source"],
            serde_json::json!({ "Task": "@scope/web#build" })
        );
        assert_eq!(lines[1]["message"], "started task");
        assert_eq!(lines[1]["fields"]["hash"], "hash-sentinel");
        assert_eq!(lines[1]["fields"]["duration_ms"], 42);
        assert_eq!(lines[1]["fields"]["escaped"], "a\"b\\c");
        assert_eq!(lines[1]["fields"]["list"], serde_json::json!(["ok", null]));
        assert!(lines[1]["fields"]["authorization"].is_null());

        assert_eq!(lines[2]["level"], "ERROR");
        assert_eq!(lines[2]["source"], serde_json::json!({ "Turbo": "scm" }));
        assert_eq!(lines[2]["message"], "scm failure");
    }

    #[test]
    fn max_bytes_limits_output() {
        let sink = FileSink::with_max_bytes(Vec::new(), 400);
        for _ in 0..10 {
            sink.emit(&LogEvent::new(
                Level::Info,
                Source::turbo(Subsystem::Cache),
                "msg",
            ));
        }
        sink.flush();

        assert!(sink.bytes_written() <= 400 + 200);
        assert!(sink.dropped_count() > 0);
    }

    #[test]
    fn io_error_increments_dropped_count() {
        struct FailWriter;
        impl Write for FailWriter {
            fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("fail"))
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let sink = FileSink::new(FailWriter);
        // The event must exceed BufWriter's 8KB buffer so the write
        // reaches the underlying FailWriter (small writes are absorbed
        // by the buffer and never hit the writer).
        let big_msg = "x".repeat(10_000);
        sink.emit(&LogEvent::new(
            Level::Info,
            Source::turbo(Subsystem::Cache),
            big_msg,
        ));
        assert_eq!(sink.dropped_count(), 1);
    }

    #[test]
    fn concurrent_writes_produce_valid_jsonl() {
        let buf = SharedBuf::default();
        let sink = Arc::new(FileSink::new(buf.clone()));
        let mut handles = vec![];
        for i in 0..10 {
            let s = Arc::clone(&sink);
            handles.push(std::thread::spawn(move || {
                for j in 0..100 {
                    s.emit(&LogEvent::new(
                        Level::Info,
                        Source::turbo(Subsystem::Cache),
                        format!("t{i}e{j}"),
                    ));
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        sink.flush();

        let output = buf.text();
        let lines: Vec<&str> = output.trim().lines().collect();
        assert_eq!(lines.len(), 1000);
        for line in &lines {
            assert!(serde_json::from_str::<serde_json::Value>(line).is_ok());
        }
    }

    #[test]
    fn concurrent_writes_with_max_bytes_bounded_overshoot() {
        let probe = FileSink::new(Vec::new());
        probe.emit(&LogEvent::new(
            Level::Info,
            Source::turbo(Subsystem::Cache),
            "msg",
        ));
        let one_event = probe.bytes_written();

        let max = one_event * 5;
        let sink = Arc::new(FileSink::with_max_bytes(Vec::new(), max));
        let mut handles = vec![];
        for i in 0..20 {
            let s = Arc::clone(&sink);
            handles.push(std::thread::spawn(move || {
                for j in 0..50 {
                    s.emit(&LogEvent::new(
                        Level::Info,
                        Source::turbo(Subsystem::Cache),
                        format!("t{i}e{j}"),
                    ));
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        sink.flush();

        assert!(
            sink.bytes_written() <= max + one_event + 50,
            "bytes_written {} exceeded bound (max={}, one_event={})",
            sink.bytes_written(),
            max,
            one_event
        );
        assert!(sink.dropped_count() > 0, "expected drops");
    }
}
