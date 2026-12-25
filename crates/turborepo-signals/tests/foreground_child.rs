#![cfg(unix)]
#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

use std::{
    io::{BufRead, BufReader},
    process::{Child, Command, Stdio},
    sync::mpsc::{self, Receiver},
    thread,
    time::Duration,
};

use serial_test::serial;
use turborepo_signals::{SignalHandler, foreground_child, listeners::get_signal, signals::Signal};

const READY: Duration = Duration::from_secs(5);

fn spawn_child() -> (Child, Receiver<String>) {
    let mut child = Command::new("sh")
        .args([
            "-c",
            "trap 'echo TERM; exit 0' TERM; trap 'echo INT; exit 0' INT; echo READY; while :; do \
             sleep 0.05; done",
        ])
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn foreground child");
    let stdout = child.stdout.take().expect("child stdout");
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    (child, rx)
}

fn expect_line(lines: &Receiver<String>, expected: &str) {
    let line = lines
        .recv_timeout(READY)
        .unwrap_or_else(|err| panic!("timed out waiting for {expected:?}: {err}"));
    assert_eq!(line, expected);
}

fn raise_interrupt() {
    // SAFETY: `raise` sends SIGINT to this process only. The guard keeps a
    // handler installed so the test process stays alive.
    unsafe { libc::raise(libc::SIGINT) };
}

#[test]
#[serial]
fn forwards_interrupt_to_the_foreground_child() {
    let (mut child, lines) = spawn_child();
    expect_line(&lines, "READY");

    let mut guard = foreground_child().expect("foreground guard");
    guard.set_child(child.id()).expect("register child");

    raise_interrupt();

    expect_line(&lines, "TERM");
    let status = child.wait().expect("wait for child");
    assert!(
        status.success(),
        "child should exit cleanly after SIGTERM: {status:?}"
    );
    drop(guard);
}

#[test]
#[serial]
fn forwards_interrupt_to_every_registered_foreground_child() {
    let (mut first, first_lines) = spawn_child();
    let (mut second, second_lines) = spawn_child();
    expect_line(&first_lines, "READY");
    expect_line(&second_lines, "READY");

    let mut first_guard = foreground_child().expect("first foreground guard");
    first_guard
        .set_child(first.id())
        .expect("register first child");
    let mut second_guard = foreground_child().expect("second foreground guard");
    second_guard
        .set_child(second.id())
        .expect("register second child");

    raise_interrupt();

    expect_line(&first_lines, "TERM");
    expect_line(&second_lines, "TERM");
    assert!(first.wait().expect("wait for first child").success());
    assert!(second.wait().expect("wait for second child").success());
    drop(first_guard);
    drop(second_guard);
}

#[test]
#[serial]
fn dropping_guard_stops_forwarding_interrupts() {
    let (mut child, lines) = spawn_child();
    expect_line(&lines, "READY");

    let mut guard = foreground_child().expect("foreground guard");
    guard.set_child(child.id()).expect("register child");
    drop(guard);

    raise_interrupt();

    assert!(
        lines.recv_timeout(Duration::from_millis(500)).is_err(),
        "a dropped guard should not forward interrupts"
    );
    child.kill().expect("kill child");
    child.wait().expect("wait for child");
}

#[test]
#[serial]
fn guard_and_signal_handler_both_receive_interrupt() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    runtime.block_on(async {
        let handler = SignalHandler::new(get_signal().expect("signal listener"));
        let subscriber = handler.subscribe().expect("subscribe");
        let (mut child, lines) = spawn_child();
        expect_line(&lines, "READY");

        let mut guard = foreground_child().expect("foreground guard");
        guard.set_child(child.id()).expect("register child");

        raise_interrupt();

        let guard = tokio::time::timeout(READY, subscriber.listen())
            .await
            .expect("signal handler notified")
            .expect("listen");
        assert_eq!(guard.signal(), Some(Signal::Interrupt));
        expect_line(&lines, "TERM");
        assert!(child.wait().expect("wait for child").success());
        drop(guard);
        handler.done().await;
    });
}
