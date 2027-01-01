//! turbo's stdout and stderr. They behave like std's, except that a reader
//! that has gone away (`turbo ls | head -1`) is not an error: the write is
//! dropped and the command keeps going.

use std::{
    fmt,
    io::{self, IsTerminal, Write},
};

pub struct IgnoreGoneReader<W>(W);

fn ignore_gone_reader<T>(result: io::Result<T>, dropped: T) -> io::Result<T> {
    match result {
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(dropped),
        result => result,
    }
}

impl<W: Write> Write for IgnoreGoneReader<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        ignore_gone_reader(self.0.write(buf), buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        ignore_gone_reader(self.0.flush(), ())
    }

    // std's handles take their lock once per `write_all` and `write_fmt`, so
    // one call's output is never interleaved with another thread's. The
    // default methods would lock once per fragment.
    fn write_all(&mut self, buf: &[u8]) -> io::Result<()> {
        ignore_gone_reader(self.0.write_all(buf), ())
    }

    fn write_fmt(&mut self, args: fmt::Arguments<'_>) -> io::Result<()> {
        ignore_gone_reader(self.0.write_fmt(args), ())
    }
}

pub type Stdout = IgnoreGoneReader<io::Stdout>;
pub type StdoutLock = IgnoreGoneReader<io::StdoutLock<'static>>;
pub type Stderr = IgnoreGoneReader<io::Stderr>;
pub type StderrLock = IgnoreGoneReader<io::StderrLock<'static>>;

#[allow(clippy::disallowed_methods)]
pub fn stdout() -> Stdout {
    IgnoreGoneReader(io::stdout())
}

#[allow(clippy::disallowed_methods)]
pub fn stderr() -> Stderr {
    IgnoreGoneReader(io::stderr())
}

/// Writes an answer that a program reads, such as a shell hook or a
/// completion list. Unlike every other write in this crate, it reports a
/// reader that has gone away, so the caller can fail the command.
#[allow(clippy::disallowed_methods)]
pub fn deliver(answer: &[u8]) -> io::Result<()> {
    io::stdout().lock().write_all(answer)
}

impl Stdout {
    pub fn lock(&self) -> StdoutLock {
        IgnoreGoneReader(self.0.lock())
    }

    pub fn is_terminal(&self) -> bool {
        self.0.is_terminal()
    }
}

impl Stderr {
    pub fn lock(&self) -> StderrLock {
        IgnoreGoneReader(self.0.lock())
    }

    pub fn is_terminal(&self) -> bool {
        self.0.is_terminal()
    }
}

#[doc(hidden)]
pub fn __stdout(args: fmt::Arguments<'_>) {
    if let Err(error) = stdout().write_fmt(args) {
        panic!("failed printing to stdout: {error}");
    }
}

#[doc(hidden)]
pub fn __stderr(args: fmt::Arguments<'_>) {
    if let Err(error) = stderr().write_fmt(args) {
        panic!("failed printing to stderr: {error}");
    }
}

/// `print!` that drops the write when the reader of stdout has gone away.
#[macro_export]
macro_rules! stdout {
    ($($arg:tt)*) => {
        $crate::__stdout(::core::format_args!($($arg)*))
    };
}

/// `println!` that drops the write when the reader of stdout has gone away.
#[macro_export]
macro_rules! stdoutln {
    () => {
        $crate::__stdout(::core::format_args!("\n"))
    };
    ($($arg:tt)*) => {
        $crate::__stdout(::core::format_args!("{}\n", ::core::format_args!($($arg)*)))
    };
}

/// `eprint!` that drops the write when the reader of stderr has gone away.
#[macro_export]
macro_rules! stderr {
    ($($arg:tt)*) => {
        $crate::__stderr(::core::format_args!($($arg)*))
    };
}

/// `eprintln!` that drops the write when the reader of stderr has gone away.
#[macro_export]
macro_rules! stderrln {
    () => {
        $crate::__stderr(::core::format_args!("\n"))
    };
    ($($arg:tt)*) => {
        $crate::__stderr(::core::format_args!("{}\n", ::core::format_args!($($arg)*)))
    };
}

#[cfg(test)]
mod tests {
    use std::{
        fmt,
        io::{self, Read, Write},
    };

    use super::IgnoreGoneReader;

    #[test]
    fn open_pipe_delivers_bytes_and_forwards_atomic_write_methods() {
        let (mut reader, writer) = io::pipe().unwrap();
        let mut out = IgnoreGoneReader(writer);

        assert_eq!(out.write(b"hello ").unwrap(), 6);
        out.write_all("café 🚀 日本語\n".as_bytes()).unwrap();
        writeln!(out, "count={}", 42).unwrap();
        out.flush().unwrap();
        drop(out);

        let mut received = Vec::new();
        reader.read_to_end(&mut received).unwrap();
        assert_eq!(
            received,
            "hello café 🚀 日本語\ncount=42\n".as_bytes(),
            "open pipe delivers exact bytes including UTF-8"
        );

        struct AtomicRecorder {
            write_all_calls: usize,
            write_fmt_calls: usize,
            bytes: Vec<u8>,
        }

        impl Write for AtomicRecorder {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.bytes.extend_from_slice(buf);
                Ok(buf.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }

            fn write_all(&mut self, buf: &[u8]) -> io::Result<()> {
                self.write_all_calls += 1;
                self.bytes.extend_from_slice(buf);
                Ok(())
            }

            fn write_fmt(&mut self, args: fmt::Arguments<'_>) -> io::Result<()> {
                self.write_fmt_calls += 1;
                fmt::write(&mut BufFmt(&mut self.bytes), args).map_err(io::Error::other)
            }
        }

        struct BufFmt<'a>(&'a mut Vec<u8>);
        impl fmt::Write for BufFmt<'_> {
            fn write_str(&mut self, s: &str) -> fmt::Result {
                self.0.extend_from_slice(s.as_bytes());
                Ok(())
            }
        }

        let mut wrapped = IgnoreGoneReader(AtomicRecorder {
            write_all_calls: 0,
            write_fmt_calls: 0,
            bytes: Vec::new(),
        });
        wrapped.write_all(b"chunk").unwrap();
        writeln!(wrapped, "-{}", 7).unwrap();
        assert_eq!(wrapped.0.write_all_calls, 1);
        assert_eq!(wrapped.0.write_fmt_calls, 1);
        assert_eq!(wrapped.0.bytes, b"chunk-7\n");
    }

    #[test]
    fn a_gone_reader_is_not_an_error() {
        let (reader, writer) = io::pipe().unwrap();
        drop(reader);
        let mut out = IgnoreGoneReader(writer);

        assert_eq!(out.write(b"dropped").unwrap(), 7);
        out.write_all(b"dropped\n").unwrap();
        writeln!(out, "dropped {}", 1).unwrap();
        out.flush().unwrap();
    }

    struct FailingWriter(io::ErrorKind);

    impl Write for FailingWriter {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::Error::from(self.0))
        }

        fn flush(&mut self) -> io::Result<()> {
            Err(io::Error::from(self.0))
        }
    }

    #[test]
    fn other_errors_come_back_unchanged() {
        for kind in [
            io::ErrorKind::StorageFull,
            io::ErrorKind::PermissionDenied,
            io::ErrorKind::Other,
        ] {
            let mut out = IgnoreGoneReader(FailingWriter(kind));

            assert_eq!(out.write(b"lost").unwrap_err().kind(), kind);
            assert_eq!(out.write_all(b"lost").unwrap_err().kind(), kind);
            assert_eq!(writeln!(out, "lost {}", 1).unwrap_err().kind(), kind);
            assert_eq!(out.flush().unwrap_err().kind(), kind);
        }

        let mut interrupted = IgnoreGoneReader(FailingWriter(io::ErrorKind::Interrupted));
        assert_eq!(
            interrupted.write(b"lost").unwrap_err().kind(),
            io::ErrorKind::Interrupted
        );
        assert_eq!(
            interrupted.flush().unwrap_err().kind(),
            io::ErrorKind::Interrupted
        );
    }
}
