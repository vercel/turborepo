use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        mpsc::{self, Receiver, SyncSender},
    },
    thread::{self, JoinHandle},
};

use chrono::{NaiveDate, Utc};
use tracing_subscriber::fmt::MakeWriter;

const CHANNEL_CAPACITY: usize = 4096;

#[derive(Clone)]
pub struct DailyFileAppender {
    inner: Arc<Inner>,
}

struct Inner {
    prefix: PathBuf,
    state: Mutex<State>,
}

struct State {
    date: NaiveDate,
    file: File,
}

impl DailyFileAppender {
    pub fn new(prefix: impl AsRef<Path>) -> io::Result<Self> {
        let prefix = prefix.as_ref().to_path_buf();
        let date = Utc::now().date_naive();
        let file = open_file(&prefix, date)?;
        Ok(Self {
            inner: Arc::new(Inner {
                prefix,
                state: Mutex::new(State { date, file }),
            }),
        })
    }
}

impl State {
    fn rotate_if_needed(&mut self, prefix: &Path) {
        let today = Utc::now().date_naive();
        if today == self.date {
            return;
        }
        match open_file(prefix, today) {
            Ok(file) => {
                let _ = self.file.flush();
                self.file = file;
                self.date = today;
            }
            Err(error) => tracing::error!("failed to rotate log file: {error}"),
        }
    }
}

fn open_file(prefix: &Path, date: NaiveDate) -> io::Result<File> {
    let mut path = prefix.as_os_str().to_owned();
    path.push(format!(".{}", date.format("%Y-%m-%d")));
    let path = PathBuf::from(path);

    let mut options = OpenOptions::new();
    options.append(true).create(true);
    match options.open(&path) {
        Ok(file) => Ok(file),
        Err(_) => {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            options.open(&path)
        }
    }
}

impl Write for DailyFileAppender {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.rotate_if_needed(&self.inner.prefix);
        state.file.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .file
            .flush()
    }
}

impl<'a> MakeWriter<'a> for DailyFileAppender {
    type Writer = DailyFileAppender;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

enum Msg {
    Data(Vec<u8>),
    Shutdown,
}

#[derive(Clone)]
pub(super) struct NonBlockingWriter {
    sender: SyncSender<Msg>,
}

pub(super) struct WorkerGuard {
    sender: Option<SyncSender<Msg>>,
    handle: Option<JoinHandle<()>>,
}

pub(super) fn non_blocking<W>(writer: W) -> (NonBlockingWriter, WorkerGuard)
where
    W: Write + Send + 'static,
{
    let (sender, receiver) = mpsc::sync_channel(CHANNEL_CAPACITY);
    let handle = thread::spawn(move || worker_loop(writer, receiver));
    (
        NonBlockingWriter {
            sender: sender.clone(),
        },
        WorkerGuard {
            sender: Some(sender),
            handle: Some(handle),
        },
    )
}

fn worker_loop<W>(mut writer: W, receiver: Receiver<Msg>)
where
    W: Write,
{
    while let Ok(Msg::Data(bytes)) = receiver.recv() {
        let _ = writer.write_all(&bytes);
        let mut shutdown = false;
        while let Ok(message) = receiver.try_recv() {
            match message {
                Msg::Data(bytes) => {
                    let _ = writer.write_all(&bytes);
                }
                Msg::Shutdown => {
                    shutdown = true;
                    break;
                }
            }
        }
        let _ = writer.flush();
        if shutdown {
            break;
        }
    }
    let _ = writer.flush();
}

impl Write for NonBlockingWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let _ = self.sender.try_send(Msg::Data(buf.to_vec()));
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }

    fn write_all(&mut self, buf: &[u8]) -> io::Result<()> {
        self.write(buf).map(|_| ())
    }
}

impl<'a> MakeWriter<'a> for NonBlockingWriter {
    type Writer = NonBlockingWriter;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

impl Drop for WorkerGuard {
    fn drop(&mut self) {
        if let Some(sender) = self.sender.take() {
            let _ = sender.send(Msg::Shutdown);
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dated_path(dir: &Path, prefix: &str) -> PathBuf {
        let date = Utc::now().date_naive().format("%Y-%m-%d");
        dir.join(format!("{prefix}.{date}"))
    }

    #[test]
    fn writes_to_dated_file() {
        let dir = tempfile::tempdir().unwrap();
        let prefix = dir.path().join("turbo.log");
        let mut appender = DailyFileAppender::new(&prefix).unwrap();
        appender.write_all(b"hello\n").unwrap();
        appender.flush().unwrap();

        let content = std::fs::read_to_string(dated_path(dir.path(), "turbo.log")).unwrap();
        assert_eq!(content, "hello\n");
    }

    #[test]
    fn non_blocking_flushes_on_guard_drop() {
        let dir = tempfile::tempdir().unwrap();
        let prefix = dir.path().join("turbo.log");
        let appender = DailyFileAppender::new(&prefix).unwrap();
        let (mut writer, guard) = non_blocking(appender);
        writer.write_all(b"buffered\n").unwrap();
        drop(writer);
        drop(guard);

        let content = std::fs::read_to_string(dated_path(dir.path(), "turbo.log")).unwrap();
        assert_eq!(content, "buffered\n");
    }
}
