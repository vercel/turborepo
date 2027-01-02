use std::{
    fmt,
    io::{self, BufRead, Read, Write},
};

use tokio::{
    io::{AsyncBufRead, AsyncReadExt, BufReader},
    sync::mpsc,
};
use tracing::trace;

use super::{Child, ChildExit};

/// Upper bound on the bytes forwarded to the output sink per read, for both
/// piped and PTY output.
const OUTPUT_CHUNK_BYTES: usize = 8 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TargetPlatform {
    Unix,
    Windows,
}

impl TargetPlatform {
    pub(crate) const fn current() -> Self {
        if cfg!(windows) {
            Self::Windows
        } else {
            Self::Unix
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ChildTransport {
    Pipe,
    Pty,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StdioSetup {
    Null,
    Piped,
}

pub(crate) const fn stdio_setup(open_stdin: bool) -> StdioSetup {
    if open_stdin {
        StdioSetup::Piped
    } else {
        StdioSetup::Null
    }
}

pub(crate) const fn should_expose_pty_stdin(open_stdin: bool) -> bool {
    open_stdin
}

pub(crate) const fn closing_stdin_ends_process(
    transport: ChildTransport,
    platform: TargetPlatform,
) -> bool {
    // Processes spawned hooked up to ConPTY on Windows immediately exit if
    // their stdin is closed.
    matches!(
        (transport, platform),
        (ChildTransport::Pty, TargetPlatform::Windows)
    )
}

pub(crate) const fn should_drop_pty_stdin_on_output_drain(platform: TargetPlatform) -> bool {
    // On Unix, drop untaken PTY stdin before reading so the master writer sends
    // EOT and releases its fd once the child exits. On Windows ConPTY, closing
    // stdin terminates the child immediately (#11808).
    matches!(platform, TargetPlatform::Unix)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum StdinSlot {
    Empty,
    PipeOpen,
    PtyOpen,
}

impl StdinSlot {
    fn from_input(input: Option<&ChildInput>) -> Self {
        match input {
            None => Self::Empty,
            Some(ChildInput::Std(_)) => Self::PipeOpen,
            Some(ChildInput::Pty(_)) => Self::PtyOpen,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum StdinOp {
    TakeWritable,
    TakeGuardOrWritable,
    DrainPtyOutput,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum StdinOutcome {
    None,
    Writable,
    Guard,
}

pub(super) const fn apply_stdin_op(
    slot: StdinSlot,
    op: StdinOp,
    platform: TargetPlatform,
) -> (StdinSlot, StdinOutcome) {
    match (slot, op) {
        (StdinSlot::Empty, _) => (StdinSlot::Empty, StdinOutcome::None),
        (StdinSlot::PipeOpen, StdinOp::TakeWritable) => (StdinSlot::Empty, StdinOutcome::None),
        (StdinSlot::PtyOpen, StdinOp::TakeWritable) => (StdinSlot::Empty, StdinOutcome::Writable),
        (StdinSlot::PipeOpen, StdinOp::TakeGuardOrWritable) => {
            (StdinSlot::Empty, StdinOutcome::Guard)
        }
        (StdinSlot::PtyOpen, StdinOp::TakeGuardOrWritable) => {
            (StdinSlot::Empty, StdinOutcome::Writable)
        }
        (StdinSlot::PipeOpen, StdinOp::DrainPtyOutput) => (StdinSlot::PipeOpen, StdinOutcome::None),
        (StdinSlot::PtyOpen, StdinOp::DrainPtyOutput) => {
            if should_drop_pty_stdin_on_output_drain(platform) {
                (StdinSlot::Empty, StdinOutcome::None)
            } else {
                (StdinSlot::PtyOpen, StdinOutcome::None)
            }
        }
    }
}

pub(super) struct ChildIO {
    pub(super) stdin: Option<ChildInput>,
    pub(super) output: Option<ChildOutput>,
}

pub(super) enum ChildInput {
    Std(tokio::process::ChildStdin),
    Pty(Box<dyn Write + Send>),
}

#[derive(Debug)]
pub struct ChildStdinGuard {
    _stdin: ChildInput,
}

pub enum ChildStdin {
    Writable(Box<dyn Write + Send>),
    Guard(ChildStdinGuard),
}

impl fmt::Debug for ChildStdin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Writable(_) => f.debug_tuple("Writable").finish(),
            Self::Guard(guard) => f.debug_tuple("Guard").field(guard).finish(),
        }
    }
}

pub(super) enum ChildOutput {
    Std {
        stdout: tokio::process::ChildStdout,
        stderr: tokio::process::ChildStderr,
    },
    Pty(Box<dyn Read + Send>),
}

impl fmt::Debug for ChildInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Std(arg0) => f.debug_tuple("Std").field(arg0).finish(),
            Self::Pty(_) => f.debug_tuple("Pty").finish(),
        }
    }
}

impl fmt::Debug for ChildOutput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Std { stdout, stderr } => f
                .debug_struct("Std")
                .field("stdout", stdout)
                .field("stderr", stderr)
                .finish(),
            Self::Pty(_) => f.debug_tuple("Pty").finish(),
        }
    }
}

impl Child {
    #[cfg(test)]
    pub(super) fn stdin_inner(&mut self) -> Option<ChildInput> {
        self.stdin
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
    }

    pub(super) fn outputs(&self) -> Option<ChildOutput> {
        self.output
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
    }

    pub fn stdin(&mut self) -> Option<Box<dyn Write + Send>> {
        let mut slot = self
            .stdin
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let (next, outcome) = apply_stdin_op(
            StdinSlot::from_input(slot.as_ref()),
            StdinOp::TakeWritable,
            TargetPlatform::current(),
        );
        let taken = matches!(next, StdinSlot::Empty)
            .then(|| slot.take())
            .flatten();
        match (outcome, taken) {
            (StdinOutcome::Writable, Some(ChildInput::Pty(stdin))) => Some(stdin),
            _ => None,
        }
    }

    pub fn take_stdin(&mut self) -> Option<ChildStdin> {
        let mut slot = self
            .stdin
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let (next, outcome) = apply_stdin_op(
            StdinSlot::from_input(slot.as_ref()),
            StdinOp::TakeGuardOrWritable,
            TargetPlatform::current(),
        );
        let taken = matches!(next, StdinSlot::Empty)
            .then(|| slot.take())
            .flatten();
        match (outcome, taken) {
            (StdinOutcome::Guard, Some(ChildInput::Std(stdin))) => {
                Some(ChildStdin::Guard(ChildStdinGuard {
                    _stdin: ChildInput::Std(stdin),
                }))
            }
            (StdinOutcome::Writable, Some(ChildInput::Pty(stdin))) => {
                Some(ChildStdin::Writable(stdin))
            }
            _ => None,
        }
    }

    /// Wait for the `Child` to exit and pipe any stdout and stderr to the
    /// provided writer.
    #[tracing::instrument(skip_all)]
    pub async fn wait_with_piped_outputs<W: Write>(
        &mut self,
        stdout_pipe: W,
    ) -> Result<Option<ChildExit>, std::io::Error> {
        match self.outputs() {
            Some(ChildOutput::Std { stdout, stderr }) => {
                self.wait_with_piped_async_outputs(
                    stdout_pipe,
                    Some(BufReader::new(stdout)),
                    Some(BufReader::new(stderr)),
                )
                .await
            }
            Some(ChildOutput::Pty(output)) => {
                let drop_stdin = {
                    let mut slot = self
                        .stdin
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    let (next, _) = apply_stdin_op(
                        StdinSlot::from_input(slot.as_ref()),
                        StdinOp::DrainPtyOutput,
                        TargetPlatform::current(),
                    );
                    matches!(next, StdinSlot::Empty)
                        .then(|| slot.take())
                        .flatten()
                };
                drop(drop_stdin);
                self.wait_with_piped_sync_output(stdout_pipe, std::io::BufReader::new(output))
                    .await
            }
            None => Ok(self.wait().await),
        }
    }

    #[tracing::instrument(skip_all)]
    async fn wait_with_piped_sync_output<R: BufRead + Send + 'static>(
        &mut self,
        mut stdout_pipe: impl Write,
        mut stdout_lines: R,
    ) -> Result<Option<ChildExit>, std::io::Error> {
        let (byte_tx, mut byte_rx) = mpsc::channel(48);
        tokio::task::spawn_blocking(move || {
            let mut buffer = vec![0; OUTPUT_CHUNK_BYTES];
            let mut last_byte = None;
            loop {
                match stdout_lines.read(&mut buffer) {
                    Ok(0) => {
                        if !matches!(last_byte, Some(b'\n')) {
                            byte_tx.blocking_send(vec![b'\n']).ok();
                        }
                        break;
                    }
                    Ok(n) => {
                        let mut bytes = Vec::with_capacity(n);
                        bytes.extend_from_slice(&buffer[..n]);
                        last_byte = bytes.last().copied();
                        if byte_tx.blocking_send(bytes).is_err() {
                            break;
                        }
                    }
                    Err(e) => return Err(e),
                }
            }
            Ok(())
        });

        let writer_fut = async {
            let mut result = Ok(());
            while let Some(bytes) = byte_rx.recv().await {
                if let Err(err) = stdout_pipe.write_all(&bytes) {
                    result = Err(err);
                    break;
                }
            }
            result
        };

        let (status, write_result) = tokio::join!(self.wait(), writer_fut);
        write_result?;
        self.cleanup_if_successful(status);

        Ok(status)
    }

    /// Wait for the `Child` to exit and pipe stdout and stderr to separate
    /// writers. Requires a piped child (such as one spawned via
    /// [`crate::ProcessManager::spawn_piped`]); on a PTY child, all output goes
    /// to `stderr_pipe`.
    #[tracing::instrument(skip_all)]
    pub async fn wait_with_split_outputs<W1: Write, W2: Write>(
        &mut self,
        stdout_pipe: W1,
        stderr_pipe: W2,
    ) -> Result<Option<ChildExit>, std::io::Error> {
        match self.outputs() {
            Some(ChildOutput::Std { stdout, stderr }) => {
                self.wait_with_async_sinks(
                    OutputSink::Split {
                        stdout: stdout_pipe,
                        stderr: stderr_pipe,
                    },
                    Some(BufReader::new(stdout)),
                    Some(BufReader::new(stderr)),
                )
                .await
            }
            Some(ChildOutput::Pty(output)) => {
                let drop_stdin = {
                    let mut slot = self
                        .stdin
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    let (next, _) = apply_stdin_op(
                        StdinSlot::from_input(slot.as_ref()),
                        StdinOp::DrainPtyOutput,
                        TargetPlatform::current(),
                    );
                    matches!(next, StdinSlot::Empty)
                        .then(|| slot.take())
                        .flatten()
                };
                drop(drop_stdin);
                self.wait_with_piped_sync_output(stderr_pipe, std::io::BufReader::new(output))
                    .await
            }
            None => Ok(self.wait().await),
        }
    }

    #[tracing::instrument(skip_all)]
    async fn wait_with_piped_async_outputs<R1: AsyncBufRead + Unpin, R2: AsyncBufRead + Unpin>(
        &mut self,
        stdout_pipe: impl Write,
        stdout_lines: Option<R1>,
        stderr_lines: Option<R2>,
    ) -> Result<Option<ChildExit>, std::io::Error> {
        self.wait_with_async_sinks(
            OutputSink::<_, std::io::Sink>::Merged(stdout_pipe),
            stdout_lines,
            stderr_lines,
        )
        .await
    }

    #[tracing::instrument(skip_all)]
    async fn wait_with_async_sinks<
        W1: Write,
        W2: Write,
        R1: AsyncBufRead + Unpin,
        R2: AsyncBufRead + Unpin,
    >(
        &mut self,
        mut sink: OutputSink<W1, W2>,
        mut stdout_lines: Option<R1>,
        mut stderr_lines: Option<R2>,
    ) -> Result<Option<ChildExit>, std::io::Error> {
        /// Reads the next chunk of the stream into `buffer`. Returns None
        /// once the stream has reached EOF.
        ///
        /// Chunk-oriented instead of line-oriented: nothing downstream of the
        /// sink is line-aware, so forwarding bounded chunks avoids one async
        /// read, wakeup, delimiter scan, and sink write per line. The buffer
        /// is flushed to the sink on every chunk, so memory stays bounded
        /// even for output without newlines.
        async fn next_chunk<R: AsyncBufRead + Unpin>(
            stream: &mut Option<R>,
            buffer: &mut Vec<u8>,
        ) -> Option<Result<(), io::Error>> {
            match stream {
                Some(stream) => {
                    buffer.clear();
                    match stream.read_buf(buffer).await {
                        Ok(0) => {
                            trace!("reached EOF");
                            None
                        }
                        Ok(_) => Some(Ok(())),
                        Err(e) => Some(Err(e)),
                    }
                }
                None => None,
            }
        }

        let mut stdout_buffer = Vec::with_capacity(OUTPUT_CHUNK_BYTES);
        let mut stderr_buffer = Vec::with_capacity(OUTPUT_CHUNK_BYTES);
        let mut stdout_ends_with_newline = true;
        let mut stderr_ends_with_newline = true;

        let mut is_exited = false;
        let mut exit_status = None;
        loop {
            tokio::select! {
                Some(result) = next_chunk(&mut stdout_lines, &mut stdout_buffer) => {
                    trace!("processing stdout chunk");
                    result?;
                    sink.write_stdout(&stdout_buffer)?;
                    stdout_ends_with_newline = stdout_buffer.last() == Some(&b'\n');
                }
                Some(result) = next_chunk(&mut stderr_lines, &mut stderr_buffer) => {
                    trace!("processing stderr chunk");
                    result?;
                    sink.write_stderr(&stderr_buffer)?;
                    stderr_ends_with_newline = stderr_buffer.last() == Some(&b'\n');
                }
                status = self.wait(), if !is_exited => {
                    trace!("child process exited: {}", self.label());
                    is_exited = true;
                    exit_status = status;
                    // Exiting does not imply EOF: output can still be buffered,
                    // or a descendant can keep either pipe open. Read all output
                    // regardless of exit status, including during shutdown.
                }
                else => {
                    trace!("flushing child stdout/stderr buffers");
                    if !stdout_ends_with_newline {
                        sink.write_stdout(b"\n")?;
                    }
                    if !stderr_ends_with_newline {
                        sink.write_stderr(b"\n")?;
                    }
                    break;
                }
            }
        }

        self.cleanup_if_successful(exit_status);
        Ok(exit_status)
    }
}

enum OutputSink<W1, W2> {
    Merged(W1),
    Split { stdout: W1, stderr: W2 },
}

impl<W1: Write, W2: Write> OutputSink<W1, W2> {
    fn write_stdout(&mut self, bytes: &[u8]) -> io::Result<()> {
        match self {
            Self::Merged(writer) | Self::Split { stdout: writer, .. } => writer.write_all(bytes),
        }
    }

    fn write_stderr(&mut self, bytes: &[u8]) -> io::Result<()> {
        match self {
            Self::Merged(writer) => writer.write_all(bytes),
            Self::Split { stderr, .. } => stderr.write_all(bytes),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex, atomic::AtomicBool};

    use futures::poll;
    use test_case::test_case;
    use tokio::{io::AsyncWriteExt, sync::watch};

    use super::*;
    use crate::child::{ChildCommandChannel, ShutdownStyle};

    fn exited_child(status: ChildExit, closing: bool) -> Child {
        let (_, exit_channel) = watch::channel(Some(status));
        let (command_channel, _) = ChildCommandChannel::new();
        Child {
            pid: None,
            #[cfg(unix)]
            target_identity: None,
            #[cfg(windows)]
            root_identity: None,
            command_channel,
            exit_channel,
            stdin: Arc::new(Mutex::new(None)),
            output: Arc::new(Mutex::new(None)),
            label: "output drain test".into(),
            shutdown_style: ShutdownStyle::Kill,
            closing: Arc::new(AtomicBool::new(closing)),
            _pty_test_guard: None,
        }
    }

    #[test_case(ChildExit::Finished(Some(0)), false; "success")]
    #[test_case(ChildExit::Finished(Some(42)), false; "failure")]
    #[test_case(ChildExit::Interrupted, true; "shutdown")]
    #[test_case(ChildExit::Killed, false; "restart")]
    #[test_case(ChildExit::KilledExternal, false; "external_kill")]
    #[tokio::test(start_paused = true)]
    async fn drains_both_streams_after_exit(status: ChildExit, closing: bool) {
        let mut child = exited_child(status, closing);
        let (mut stdout_tx, stdout_rx) = tokio::io::duplex(1024);
        let (mut stderr_tx, stderr_rx) = tokio::io::duplex(1024);
        let mut output = Vec::new();
        {
            let drain = child.wait_with_piped_async_outputs(
                &mut output,
                Some(BufReader::new(stdout_rx)),
                Some(BufReader::new(stderr_rx)),
            );
            tokio::pin!(drain);
            assert!(poll!(drain.as_mut()).is_pending());
            tokio::time::advance(std::time::Duration::from_secs(10)).await;
            assert!(poll!(drain.as_mut()).is_pending());

            let stdout = async move {
                stdout_tx.write_all(&vec![b'x'; 262144]).await.unwrap();
                stdout_tx.write_all(b"\nFINAL_STDOUT\n").await.unwrap();
            };
            let stderr = async move {
                stderr_tx.write_all(&vec![b'y'; 262144]).await.unwrap();
                stderr_tx.write_all(b"\nFINAL_STDERR\n").await.unwrap();
            };
            let (exit, (), ()) = tokio::join!(drain, stdout, stderr);
            assert_eq!(exit.unwrap(), Some(status));
        }
        assert_eq!(output.iter().filter(|&&b| b == b'x').count(), 262144);
        assert_eq!(output.iter().filter(|&&b| b == b'y').count(), 262144);
        let output = String::from_utf8(output).unwrap();
        assert!(output.contains("FINAL_STDOUT\n"));
        assert!(output.contains("FINAL_STDERR\n"));
    }

    #[test_case(false; "stdout")]
    #[test_case(true; "stderr")]
    #[tokio::test]
    async fn failure_drains_with_slow_sink(use_stderr: bool) {
        struct SlowSink(Vec<u8>);
        impl Write for SlowSink {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                std::thread::sleep(std::time::Duration::from_millis(200));
                self.0.extend_from_slice(bytes);
                Ok(bytes.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let status = ChildExit::Finished(Some(42));
        let mut child = exited_child(status, false);
        let (mut tx, rx) = tokio::io::duplex(8192);
        let mut output = SlowSink(Vec::new());
        let mut expected = vec![0xff; 32768];
        expected.extend_from_slice(b"FINAL_LINE");
        {
            let (stdout, stderr) = if use_stderr {
                (None, Some(BufReader::new(rx)))
            } else {
                (Some(BufReader::new(rx)), None)
            };
            let drain = child.wait_with_piped_async_outputs(&mut output, stdout, stderr);
            tokio::pin!(drain);
            assert!(poll!(drain.as_mut()).is_pending());
            let producer = async {
                tx.write_all(&expected).await.unwrap();
                drop(tx);
            };
            let (exit, ()) = tokio::join!(drain, producer);
            assert_eq!(exit.unwrap(), Some(status));
        }
        expected.push(b'\n');
        assert_eq!(output.0, expected);
    }

    #[test]
    fn stdin_policy_single_step_transition_table() {
        assert_eq!(stdio_setup(false), StdioSetup::Null);
        assert_eq!(stdio_setup(true), StdioSetup::Piped);
        assert!(!should_expose_pty_stdin(false));
        assert!(should_expose_pty_stdin(true));

        for transport in [ChildTransport::Pipe, ChildTransport::Pty] {
            for platform in [TargetPlatform::Unix, TargetPlatform::Windows] {
                let expected = matches!(
                    (transport, platform),
                    (ChildTransport::Pty, TargetPlatform::Windows)
                );
                assert_eq!(closing_stdin_ends_process(transport, platform), expected);
            }
        }

        for platform in [TargetPlatform::Unix, TargetPlatform::Windows] {
            assert_eq!(
                should_drop_pty_stdin_on_output_drain(platform),
                platform == TargetPlatform::Unix
            );
            for slot in [StdinSlot::Empty, StdinSlot::PipeOpen, StdinSlot::PtyOpen] {
                for op in [
                    StdinOp::TakeWritable,
                    StdinOp::TakeGuardOrWritable,
                    StdinOp::DrainPtyOutput,
                ] {
                    let (next, outcome) = apply_stdin_op(slot, op, platform);
                    match (slot, op, platform) {
                        (StdinSlot::Empty, _, _) => {
                            assert_eq!((next, outcome), (StdinSlot::Empty, StdinOutcome::None));
                        }
                        (StdinSlot::PipeOpen, StdinOp::TakeWritable, _) => {
                            assert_eq!((next, outcome), (StdinSlot::Empty, StdinOutcome::None));
                        }
                        (StdinSlot::PtyOpen, StdinOp::TakeWritable, _) => {
                            assert_eq!((next, outcome), (StdinSlot::Empty, StdinOutcome::Writable));
                        }
                        (StdinSlot::PipeOpen, StdinOp::TakeGuardOrWritable, _) => {
                            assert_eq!((next, outcome), (StdinSlot::Empty, StdinOutcome::Guard));
                        }
                        (StdinSlot::PtyOpen, StdinOp::TakeGuardOrWritable, _) => {
                            assert_eq!((next, outcome), (StdinSlot::Empty, StdinOutcome::Writable));
                        }
                        (StdinSlot::PipeOpen, StdinOp::DrainPtyOutput, _) => {
                            assert_eq!((next, outcome), (StdinSlot::PipeOpen, StdinOutcome::None));
                        }
                        (StdinSlot::PtyOpen, StdinOp::DrainPtyOutput, TargetPlatform::Unix) => {
                            assert_eq!((next, outcome), (StdinSlot::Empty, StdinOutcome::None));
                        }
                        (StdinSlot::PtyOpen, StdinOp::DrainPtyOutput, TargetPlatform::Windows) => {
                            assert_eq!((next, outcome), (StdinSlot::PtyOpen, StdinOutcome::None));
                        }
                    }
                }
            }
        }
    }

    mod stdin_proptest {
        use proptest::prelude::*;

        use super::*;

        fn initial_slot_strategy() -> impl Strategy<Value = StdinSlot> {
            prop_oneof![
                Just(StdinSlot::Empty),
                Just(StdinSlot::PipeOpen),
                Just(StdinSlot::PtyOpen),
            ]
        }

        fn op_strategy() -> impl Strategy<Value = StdinOp> {
            prop_oneof![
                Just(StdinOp::TakeWritable),
                Just(StdinOp::TakeGuardOrWritable),
                Just(StdinOp::DrainPtyOutput),
            ]
        }

        fn platform_strategy() -> impl Strategy<Value = TargetPlatform> {
            prop_oneof![Just(TargetPlatform::Unix), Just(TargetPlatform::Windows)]
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(256))]

            #[test]
            fn stdin_op_histories_never_duplicate_handles_or_close_windows_conpty_on_drain(
                initial in initial_slot_strategy(),
                platform in platform_strategy(),
                ops in prop::collection::vec(op_strategy(), 1..20),
            ) {
                let mut slot = initial;
                let mut handles_taken = 0usize;

                for op in ops {
                    let prev = slot;
                    let (next, outcome) = apply_stdin_op(slot, op, platform);
                    slot = next;

                    if outcome != StdinOutcome::None {
                        handles_taken += 1;
                        prop_assert_eq!(next, StdinSlot::Empty);
                    }
                    // Once empty, stdin never becomes open again.
                    if prev == StdinSlot::Empty {
                        prop_assert_eq!(next, StdinSlot::Empty);
                        prop_assert_eq!(outcome, StdinOutcome::None);
                    }
                    // Windows ConPTY output drain never drops an untaken PTY stdin (#11808).
                    if prev == StdinSlot::PtyOpen
                        && op == StdinOp::DrainPtyOutput
                        && platform == TargetPlatform::Windows
                    {
                        prop_assert_eq!(next, StdinSlot::PtyOpen);
                    }
                    // Unix PTY output drain always drops untaken PTY stdin so readers reach EOF.
                    if prev == StdinSlot::PtyOpen
                        && op == StdinOp::DrainPtyOutput
                        && platform == TargetPlatform::Unix
                    {
                        prop_assert_eq!(next, StdinSlot::Empty);
                    }
                    // Pipe stdin is never writable; TakeGuardOrWritable yields Guard while
                    // TakeWritable drops it (sending EOF to blocked/persistent processes).
                    if prev == StdinSlot::PipeOpen {
                        prop_assert_ne!(outcome, StdinOutcome::Writable);
                    }
                }

                prop_assert!(handles_taken <= 1);
            }
        }
    }
}
