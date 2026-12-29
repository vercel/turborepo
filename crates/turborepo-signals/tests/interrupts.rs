#![cfg(unix)]
#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

use std::time::Duration;

use serial_test::serial;
use turborepo_signals::{Interrupts, foreground_child, signals::Signal};

fn raise_interrupt() {
    // SAFETY: `raise` sends SIGINT to this process only. The guard keeps a
    // handler installed so the test process stays alive.
    unsafe { libc::raise(libc::SIGINT) };
}

#[tokio::test]
#[serial]
async fn ctrl_c_wait_observes_sigint() {
    let _guard = foreground_child().expect("foreground guard");
    let wait = tokio::spawn(Interrupts::ctrl_c());
    tokio::time::sleep(Duration::from_millis(50)).await;

    raise_interrupt();

    let signal = tokio::time::timeout(Duration::from_secs(1), wait)
        .await
        .expect("ctrl_c should resolve after SIGINT")
        .unwrap()
        .unwrap();
    assert_eq!(signal, Signal::Interrupt);
}
