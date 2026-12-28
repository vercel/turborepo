use std::{
    fs::File,
    io::{BufWriter, ErrorKind, Read, Write},
};

use tracing::debug;
use turbopath::AbsoluteSystemPath;

use crate::Error;

const LOG_FILE_BUFFER_BYTES: usize = 64 * 1024;

/// Receives logs and multiplexes them to a log file and/or a prefixed
/// writer
pub struct LogWriter<W> {
    log_file: Option<BufWriter<File>>,
    writer: Option<W>,
}

impl<W> Default for LogWriter<W> {
    fn default() -> Self {
        Self {
            log_file: None,
            writer: None,
        }
    }
}

impl<W: Write> LogWriter<W> {
    pub fn with_log_file(&mut self, log_file_path: &AbsoluteSystemPath) -> Result<(), Error> {
        log_file_path.ensure_dir().map_err(|err| {
            turborepo_log::warn(
                turborepo_log::Source::turbo(turborepo_log::Subsystem::Logs),
                format!("error creating log file directory: {err:?}"),
            )
            .emit();
            Error::CannotWriteLogs(err)
        })?;

        let log_file = log_file_path.create().map_err(|err| {
            turborepo_log::warn(
                turborepo_log::Source::turbo(turborepo_log::Subsystem::Logs),
                format!("error creating log file: {err:?}"),
            )
            .emit();
            Error::CannotWriteLogs(err)
        })?;

        self.log_file = Some(BufWriter::with_capacity(LOG_FILE_BUFFER_BYTES, log_file));

        Ok(())
    }

    pub fn with_writer(&mut self, writer: W) {
        self.writer = Some(writer);
    }
}

impl<W: Write> Write for LogWriter<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match (&mut self.log_file, &mut self.writer) {
            (Some(log_file), Some(prefixed_writer)) => {
                let _ = prefixed_writer.write(buf)?;
                log_file.write(buf)
            }
            (Some(log_file), None) => log_file.write(buf),
            (None, Some(prefixed_writer)) => prefixed_writer.write(buf),
            (None, None) => {
                debug!(
                    "No log file or prefixed writer to write to. This should only happen when \
                     both caching is disabled and output logs are set to none."
                );

                Ok(buf.len())
            }
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        if let Some(log_file) = &mut self.log_file {
            log_file.flush()?;
        }
        if let Some(prefixed_writer) = &mut self.writer {
            prefixed_writer.flush()?;
        }

        Ok(())
    }
}

pub(crate) fn replay_logs<W: Write>(
    output: W,
    log_file_name: &AbsoluteSystemPath,
) -> Result<(), Error> {
    debug!("start replaying logs");

    let log_file = File::open(log_file_name).map_err(|err| {
        turborepo_log::warn(
            turborepo_log::Source::turbo(turborepo_log::Subsystem::Logs),
            format!("error opening log file: {err:?}"),
        )
        .emit();
        Error::CannotReadLogs(err)
    })?;

    replay_lines(output, log_file).map_err(Error::CannotReadLogs)?;

    debug!("finish replaying logs");

    Ok(())
}

fn replay_lines<W: Write, R: Read>(mut output: W, mut reader: R) -> std::io::Result<()> {
    const REPLAY_CHUNK_BYTES: usize = 64 * 1024;

    let mut buffer = vec![0u8; REPLAY_CHUNK_BYTES];
    let mut pending = 0;
    loop {
        if pending == buffer.len() {
            buffer.resize(buffer.len() * 2, 0);
        }
        let read = match reader.read(&mut buffer[pending..]) {
            Ok(0) => break,
            Ok(read) => read,
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        };
        let end = pending + read;
        match buffer[pending..end].iter().rposition(|&b| b == b'\n') {
            Some(index) => {
                let lines_end = pending + index + 1;
                output.write_all(&buffer[..lines_end])?;
                buffer.copy_within(lines_end..end, 0);
                pending = end - lines_end;
            }
            None => pending = end,
        }
    }

    if pending > 0 {
        buffer.truncate(pending);
        buffer.push(b'\n');
        output.write_all(&buffer)?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{fs, io::Write};

    use anyhow::Result;
    use tempfile::tempdir;
    use turbopath::AbsoluteSystemPathBuf;

    use crate::{LogWriter, logs::replay_logs};

    #[test]
    fn test_log_writer() -> Result<()> {
        let dir = tempdir()?;
        let log_file_path = AbsoluteSystemPathBuf::try_from(dir.path().join("test.txt"))?;
        let mut display_output = Vec::new();
        let mut log_writer = LogWriter::default();

        log_writer.with_log_file(&log_file_path)?;
        log_writer.with_writer(&mut display_output);

        writeln!(log_writer, "one fish")?;
        writeln!(log_writer, "two fish")?;

        log_writer.flush()?;

        assert_eq!(String::from_utf8(display_output)?, "one fish\ntwo fish\n");

        let log_file_contents = log_file_path.read_to_string()?;
        assert_eq!(log_file_contents, "one fish\ntwo fish\n");

        Ok(())
    }

    #[test]
    fn test_replay_logs() -> Result<()> {
        let dir = tempdir()?;
        let log_file_path = AbsoluteSystemPathBuf::try_from(dir.path().join("test.txt"))?;
        fs::write(&log_file_path, "one fish\ntwo fish\n")?;
        let mut output = Vec::new();
        replay_logs(&mut output, &log_file_path)?;
        assert_eq!(String::from_utf8(output)?, "one fish\ntwo fish\n");
        Ok(())
    }

    #[derive(Default)]
    struct WriteRecorder(Vec<Vec<u8>>);

    impl Write for WriteRecorder {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.push(buf.to_vec());
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn replay_per_line(contents: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        for line in contents.split_inclusive(|b| *b == b'\n') {
            out.extend_from_slice(line);
            if !line.ends_with(b"\n") {
                out.push(b'\n');
            }
        }
        out
    }

    #[test]
    fn test_replay_lines_writes_whole_lines_in_chunks() -> Result<()> {
        let mut contents = Vec::new();
        for i in 0..20_000 {
            contents.extend_from_slice(format!("line {i}\r\n").as_bytes());
            if i % 1000 == 0 {
                contents.extend(std::iter::repeat_n(b'x', 150_000));
                contents.push(b'\n');
            }
        }
        contents.extend_from_slice(b"no trailing newline");

        let mut recorder = WriteRecorder::default();
        super::replay_lines(&mut recorder, contents.as_slice())?;

        assert!(recorder.0.len() < 1000, "replay should write in chunks");
        assert!(recorder.0.iter().all(|chunk| chunk.ends_with(b"\n")));
        assert_eq!(recorder.0.concat(), replay_per_line(&contents));
        Ok(())
    }

    #[test]
    fn test_replay_lines_empty() -> Result<()> {
        let mut recorder = WriteRecorder::default();
        super::replay_lines(&mut recorder, &b""[..])?;
        assert!(recorder.0.is_empty());
        Ok(())
    }

    #[test]
    fn test_replay_logs_invalid_utf8() -> Result<()> {
        let dir = tempdir()?;
        let log_file_path = AbsoluteSystemPathBuf::try_from(dir.path().join("test.txt"))?;
        fs::write(&log_file_path, [0, 159, 146, 150, b'\n'])?;
        let mut output = Vec::new();
        replay_logs(&mut output, &log_file_path)?;
        assert_eq!(output, [0, 159, 146, 150, b'\n']);
        Ok(())
    }
}
