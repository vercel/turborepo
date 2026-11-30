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
    use std::io::{self, Write};

    use super::IgnoreGoneReader;

    #[test]
    fn a_gone_reader_is_not_an_error() {
        let (reader, writer) = io::pipe().unwrap();
        drop(reader);
        let mut out = IgnoreGoneReader(writer);

        out.write_all(b"dropped\n").unwrap();
        writeln!(out, "dropped {}", 1).unwrap();
        out.flush().unwrap();
    }

    struct Full;

    impl Write for Full {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::ErrorKind::StorageFull.into())
        }

        fn flush(&mut self) -> io::Result<()> {
            Err(io::ErrorKind::StorageFull.into())
        }
    }

    #[test]
    fn other_errors_come_back_unchanged() {
        let mut out = IgnoreGoneReader(Full);

        assert_eq!(
            out.write_all(b"lost").unwrap_err().kind(),
            io::ErrorKind::StorageFull
        );
        assert_eq!(out.flush().unwrap_err().kind(), io::ErrorKind::StorageFull);
    }
}
